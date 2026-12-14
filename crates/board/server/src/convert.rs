//! The board's model (mascc-board) to and from the wire (mascc.board.v1): actors, items, tasks, events, grants,
//! schemas, errors, and JSON as `google.protobuf.Value`.

use mascc_board::{self as board, model, Actor, BoardError, Code, Header, Item, Tier};
use mascc_identity::{Grant, Kind, Pattern, Principal, ProfileName, Subject, Verb, Verbs};
use mascc_proto::board::v1 as pb;
use prost_types::value::Kind as VKind;

/// A board error as the wire's detail (§11): code, reason, message, next, revision, and its code's fields.
pub fn error(e: &BoardError) -> pb::BoardError {
    let d = &e.details;
    pb::BoardError {
        code: e.code.as_str().into(),
        reason: e.reason.clone().unwrap_or_default(),
        message: e.message.clone(),
        next: e.next().into(),
        revision: e.revision as i64,
        current_revision: d.current_revision.map(|r| r as i64),
        newer: d.newer.clone(),
        labels: d.labels.clone().into_iter().collect(),
        holder: d.holder.clone(),
        state: d.state.clone(),
        path: d.path.clone(),
        oldest_cursor: d.oldest_cursor.clone(),
        verb: d.verb.clone(),
        channel: d.channel.clone(),
        decided_by: d.decided_by_id.clone().or_else(|| d.decided_by.clone()),
        retry_after_ms: d.retry_after_ms,
    }
}

/// A failed call's status (§11).
pub fn status(e: &BoardError) -> tonic::Status {
    mascc_proto::board::error_status(error(e))
}

pub fn invalid(reason: &str, message: impl Into<String>) -> BoardError {
    BoardError::invalid(reason, message)
}

pub fn header(h: &Header) -> Option<pb::ResponseHeader> {
    Some(pb::ResponseHeader { revision: h.revision as i64, cursor: h.cursor.to_string(), replayed: h.replayed })
}

// ---------------------------------------------------------------- JSON

pub fn json_to_value(v: &serde_json::Value) -> prost_types::Value {
    let kind = match v {
        serde_json::Value::Null => VKind::NullValue(0),
        serde_json::Value::Bool(b) => VKind::BoolValue(*b),
        serde_json::Value::Number(n) => VKind::NumberValue(n.as_f64().unwrap_or(0.0)),
        serde_json::Value::String(s) => VKind::StringValue(s.clone()),
        serde_json::Value::Array(a) => VKind::ListValue(prost_types::ListValue { values: a.iter().map(json_to_value).collect() }),
        serde_json::Value::Object(_) => VKind::StructValue(json_to_struct(v)),
    };
    prost_types::Value { kind: Some(kind) }
}

/// A JSON object as a Struct (anything else: an empty one).
pub fn json_to_struct(v: &serde_json::Value) -> prost_types::Struct {
    prost_types::Struct { fields: v.as_object().map(|o| o.iter().map(|(k, v)| (k.clone(), json_to_value(v))).collect()).unwrap_or_default() }
}

/// A Value as JSON. A number that is integral is an integer, so that `{"type": "integer"}` accepts what a client
/// sent as `3` (a Value carries every number as a double).
pub fn value_to_json(v: &prost_types::Value) -> serde_json::Value {
    match &v.kind {
        None | Some(VKind::NullValue(_)) => serde_json::Value::Null,
        Some(VKind::BoolValue(b)) => (*b).into(),
        Some(VKind::NumberValue(n)) => number(*n),
        Some(VKind::StringValue(s)) => s.clone().into(),
        Some(VKind::ListValue(l)) => l.values.iter().map(value_to_json).collect(),
        Some(VKind::StructValue(s)) => struct_to_json(s),
    }
}

fn number(n: f64) -> serde_json::Value {
    if n.fract() == 0.0 && n.abs() < 9.007_199_254_740_992e15 {
        if n < 0.0 {
            return serde_json::Value::from(n as i64);
        }
        return serde_json::Value::from(n as u64);
    }
    serde_json::Number::from_f64(n).map(serde_json::Value::Number).unwrap_or(serde_json::Value::Null)
}

/// A Struct as a JSON object, its keys in sorted order (a Struct's map has none; with serde_json's `preserve_order`,
/// as in the binary, the order would otherwise be the map's, and JSON Schema `$ref` resolution must not depend on it).
pub fn struct_to_json(s: &prost_types::Struct) -> serde_json::Value {
    let sorted: std::collections::BTreeMap<&String, &prost_types::Value> = s.fields.iter().collect();
    serde_json::Value::Object(sorted.into_iter().map(|(k, v)| (k.clone(), value_to_json(v))).collect())
}

// ---------------------------------------------------------------- actors

/// A model actor on the wire: the principal's bare name, its profile, its kind.
pub fn actor(a: &Actor) -> pb::Actor {
    pb::Actor { principal: a.principal.name().into(), profile: a.profile.as_ref().map(|p| p.to_string()).unwrap_or_default(), kind: a.kind().as_str().into() }
}

/// A wire actor: a person unless its kind says `service`. Errors name the field.
pub fn actor_in(a: &pb::Actor, field: &str) -> Result<Actor, BoardError> {
    let kind = match a.kind.as_str() {
        "" | "person" => Kind::Person,
        "service" => Kind::Service,
        k => return Err(BoardError::field(format!("{field}: kind {k:?}: person or service"))),
    };
    let principal = Principal::new(kind, a.principal.clone()).map_err(|e| BoardError::field(format!("{field}: {e}")))?;
    let profile = match a.profile.as_str() {
        "" => None,
        p => Some(ProfileName::new(p).map_err(|e| BoardError::field(format!("{field}: {e}")))?),
    };
    Ok(Actor { principal, profile })
}

pub fn actors_in(v: &[pb::Actor], field: &str) -> Result<Vec<Actor>, BoardError> {
    v.iter().enumerate().map(|(i, a)| actor_in(a, &format!("{field}[{i}]"))).collect()
}

/// An actor by name (§1.4): `ada`, `fx via ada`; the principal may be written `person:ada` or `service:ci`.
pub fn actor_named(s: &str) -> Result<Actor, BoardError> {
    let principal = |p: &str| -> Result<Principal, BoardError> {
        let p = p.trim();
        if p.contains(':') {
            return Principal::parse(p).map_err(|e| BoardError::field(e.to_string()));
        }
        Principal::person(p).map_err(|e| BoardError::field(e.to_string()))
    };
    match s.split_once(" via ") {
        Some((prof, p)) => Ok(Actor { principal: principal(p)?, profile: Some(ProfileName::new(prof.trim()).map_err(|e| BoardError::field(e.to_string()))?) }),
        None => Ok(Actor { principal: principal(s)?, profile: None }),
    }
}

pub fn tier(t: Tier) -> pb::Tier {
    match t {
        Tier::Observed => pb::Tier::Observed,
        Tier::Agent => pb::Tier::Agent,
        Tier::Person => pb::Tier::Person,
    }
}

// ---------------------------------------------------------------- items

pub fn state(s: model::TaskState) -> pb::TaskState {
    use model::TaskState as S;
    match s {
        S::Open => pb::TaskState::Open,
        S::Claimed => pb::TaskState::Claimed,
        S::Active => pb::TaskState::Active,
        S::InputRequired => pb::TaskState::InputRequired,
        S::InReview => pb::TaskState::InReview,
        S::Done => pb::TaskState::Done,
        S::Failed => pb::TaskState::Failed,
        S::Canceled => pb::TaskState::Canceled,
    }
}

pub fn state_in(s: i32) -> Result<model::TaskState, BoardError> {
    use model::TaskState as S;
    Ok(match pb::TaskState::try_from(s).map_err(|_| BoardError::field(format!("task state {s} is not a state of §5.2")))? {
        pb::TaskState::Unspecified => return Err(BoardError::field("task state: unspecified")),
        pb::TaskState::Open => S::Open,
        pb::TaskState::Claimed => S::Claimed,
        pb::TaskState::Active => S::Active,
        pb::TaskState::InputRequired => S::InputRequired,
        pb::TaskState::InReview => S::InReview,
        pb::TaskState::Done => S::Done,
        pb::TaskState::Failed => S::Failed,
        pb::TaskState::Canceled => S::Canceled,
    })
}

pub fn block(b: &model::DataBlock) -> pb::DataBlock {
    pb::DataBlock { schema: b.schema.clone(), version: b.version as i32, data: Some(json_to_value(&b.data)) }
}

pub fn blocks_in(v: &[pb::DataBlock]) -> Result<Vec<model::DataBlock>, BoardError> {
    v.iter()
        .enumerate()
        .map(|(i, b)| {
            let version = u32::try_from(b.version).ok().filter(|v| *v > 0).ok_or_else(|| BoardError::field(format!("data[{i}]: version {}: a positive integer", b.version)))?;
            Ok(model::DataBlock::new(b.schema.clone(), version, b.data.as_ref().map(value_to_json).unwrap_or(serde_json::Value::Null)))
        })
        .collect()
}

pub fn reference(r: &model::Ref) -> pb::Ref {
    pb::Ref { kind: r.kind.clone(), value: r.value.clone(), repo: r.repo.clone() }
}

pub fn refs_in(v: &[pb::Ref]) -> Vec<model::Ref> {
    v.iter().map(|r| model::Ref { kind: r.kind.clone(), value: r.value.clone(), repo: r.repo.clone() }).collect()
}

fn result(r: &model::TaskResult) -> pb::TaskResult {
    pb::TaskResult { text: r.text.clone(), data: r.data.iter().map(block).collect(), refs: r.refs.iter().map(reference).collect() }
}

pub fn task(t: &model::Task) -> pb::Task {
    pb::Task {
        state: state(t.state) as i32,
        ready: t.ready,
        owner: t.owner.as_ref().map(actor),
        pinned: t.pinned.as_ref().map(actor),
        holder: t.holder.as_ref().map(actor),
        acceptance: t.acceptance.as_ref().map(|a| pb::Acceptance { text: a.text.clone(), command: a.command.clone() }),
        scope: t.scope.clone(),
        result: t.result.as_ref().map(result),
        attempts: t.attempts as i32,
        max_attempts: t.max_attempts as i32,
        progress: t.progress.clone().unwrap_or_default(),
        verified: t.verified.clone(),
        state_reason: t.state_reason.clone(),
        claim: t.claim.as_ref().map(claim),
        state_before_block: t.state_before_block.map(|s| state(s) as i32).unwrap_or(0),
    }
}

pub fn item(i: &Item) -> pb::Item {
    pb::Item {
        id: i.id.clone(),
        kind: i.kind.clone(),
        message_kind_name: i.message_kind.clone().unwrap_or_default(),
        channel: i.channel.clone(),
        seq: i.seq as i64,
        thread: i.thread.clone(),
        reply_to: i.reply_to.clone(),
        author: Some(actor(&i.author)),
        tier: tier(i.tier) as i32,
        to: i.to.iter().map(actor).collect(),
        title: i.title.clone(),
        text: i.text.clone(),
        labels: i.labels.clone().into_iter().collect(),
        data: i.data.iter().map(block).collect(),
        refs: i.refs.iter().map(reference).collect(),
        reactions: i.reactions.iter().map(|r| pb::Reaction { reaction: r.reaction.clone(), actors: r.actors.iter().map(actor).collect() }).collect(),
        task: i.task.as_ref().map(task),
        revision: i.revision as i64,
        created_at: i.created_at,
        edited_at: i.edited_at,
        deleted: i.deleted,
        hops: i.hops,
        proposal_status: i.proposal_status.clone(),
        short_key: if i.short_key.is_empty() { mascc_board::key_of(&i.channel, i.seq) } else { i.short_key.clone() },
    }
}

pub fn channel(c: &model::ChannelInfo) -> pb::Channel {
    pb::Channel {
        name: c.name.clone(),
        last_seq: c.last_seq as i64,
        unread: c.unread.unwrap_or(0) as i64,
        mentions: c.mentions.unwrap_or(0) as i64,
        direct: c.name.starts_with("direct/"),
    }
}

pub fn thread(t: &model::ThreadInfo) -> pb::ThreadSummary {
    pb::ThreadSummary { root: Some(item(&t.root)), replies: t.replies as i64, last: Some(item(&t.last)), unread: t.unread as i64, following: t.following }
}

pub fn schema(s: &model::Schema, with_document: bool) -> pb::Schema {
    pb::Schema { name: s.name.clone(), version: s.version as i32, document: with_document.then(|| json_to_struct(&s.document)), revision: s.revision as i64 }
}

// ---------------------------------------------------------------- tasks

pub fn claim(c: &model::Claim) -> pb::Claim {
    pb::Claim {
        id: c.id.clone(),
        task: c.task.clone(),
        holder: Some(actor(&c.holder)),
        token: c.token as i64,
        attempt: c.attempt as i32,
        taken_at: c.taken_at,
        expires_at: c.expires_at,
        lease_ms: c.lease_ms,
        renew_after_ms: c.renew_after_ms,
        capped: c.capped,
        progress: c.progress.clone().unwrap_or_default(),
    }
}

pub fn edge(e: &board::Edge) -> pb::Edge {
    pb::Edge {
        id: e.id.clone(),
        from_item: e.from_item.clone(),
        to_item: e.to_item.clone(),
        r#type: e.edge_type.clone(),
        blocking: e.blocking,
        data: e.data.as_ref().map(json_to_struct),
        author: Some(actor(&e.author)),
        revision: e.revision as i64,
    }
}

pub fn result_in(r: Option<&pb::TaskResult>) -> Result<model::TaskResult, BoardError> {
    let Some(r) = r else { return Ok(model::TaskResult::default()) };
    Ok(model::TaskResult { text: r.text.clone(), data: blocks_in(&r.data)?, refs: refs_in(&r.refs) })
}

fn opt_actor(a: Option<&pb::Actor>, field: &str) -> Result<Option<Actor>, BoardError> {
    a.filter(|a| !a.principal.is_empty()).map(|a| actor_in(a, field)).transpose()
}

pub fn task_draft_in(d: Option<&pb::TaskDraft>) -> Result<board::TaskDraft, BoardError> {
    let d = d.cloned().unwrap_or_default();
    Ok(board::TaskDraft {
        title: d.title,
        text: d.text,
        labels: d.labels.into_iter().collect(),
        data: blocks_in(&d.data)?,
        refs: refs_in(&d.refs),
        owner: opt_actor(d.owner.as_ref(), "owner")?,
        pinned: opt_actor(d.pinned.as_ref(), "pinned")?,
        acceptance: d.acceptance.map(|a| model::Acceptance { text: a.text, command: a.command }),
        scope: d.scope,
        max_attempts: d.max_attempts.map(|n| n.max(0) as u32),
        needs: d.needs,
        parent: d.parent,
    })
}

pub fn assign_in(r: &pb::AssignTaskRequest) -> Result<board::AssignTask, BoardError> {
    Ok(board::AssignTask {
        owner: opt_actor(r.owner.as_ref(), "owner")?,
        pinned: opt_actor(r.pinned.as_ref(), "pinned")?,
        unpin: r.unpin,
        max_attempts: r.max_attempts.map(|n| n.max(0) as u32),
    })
}

// ---------------------------------------------------------------- the inbox

pub fn wake(w: &board::Wake) -> pb::Wake {
    pb::Wake {
        id: w.id.clone(),
        actor: Some(actor(&w.actor)),
        thread: w.thread.clone(),
        channel: w.channel.clone(),
        reason: w.reason.clone(),
        first_item: w.first_item.clone(),
        priority: w.priority,
        not_before: w.not_before,
        count: w.count as i32,
        created_at: w.created_at,
        deferred_by: w.deferred_by.clone(),
    }
}

pub fn digest(d: &board::Digest) -> pb::Digest {
    pb::Digest {
        sections: d.sections.iter().map(|s| pb::DigestSection { name: s.name.clone(), items: s.items.iter().map(item).collect() }).collect(),
        rest: d.rest.iter().map(|r| pb::DigestRest { channel: r.channel.clone(), count: r.count as i64, cursor: r.cursor.to_string() }).collect(),
        bytes: d.bytes as i64,
        cursor: d.cursor.to_string(),
    }
}

pub fn delivery(d: &board::Delivery) -> pb::Delivery {
    use board::DeliveryOutcome as O;
    let outcome = match d.outcome {
        O::Woke => pb::DeliveryOutcome::Woke,
        O::Debounced => pb::DeliveryOutcome::Debounced,
        O::Held => pb::DeliveryOutcome::Held,
        O::Deferred => pb::DeliveryOutcome::Deferred,
        O::NotWaking => pb::DeliveryOutcome::NotWaking,
    };
    pb::Delivery { actor: Some(actor(&d.actor)), outcome: outcome as i32, wake: d.wake.clone(), brake: d.brake.clone(), not_before: d.not_before }
}

fn presence(p: &board::PresenceInfo) -> pb::PresenceChange {
    let v = match p.presence {
        board::Presence::Active => pb::Presence::Active,
        board::Presence::Idle => pb::Presence::Idle,
        board::Presence::Gone => pb::Presence::Gone,
    };
    pb::PresenceChange { actor: Some(actor(&p.actor)), presence: v as i32 }
}

// ---------------------------------------------------------------- grants

/// A grant on the wire: its id, the principal by name (`*` for everyone), the profile, the pattern, the verbs.
pub fn grant(g: &Grant, revision: u64) -> pb::Grant {
    let (principal, profile) = match &g.subject {
        Subject::Everyone => ("*".to_string(), String::new()),
        Subject::Principal(p) => (principal_name(p), String::new()),
        Subject::Profile(p, n) => (principal_name(p), n.to_string()),
    };
    pb::Grant { id: board::grant_id(g), principal, profile, pattern: g.pattern.to_string(), verbs: g.verbs.iter().map(|v| v.as_str().to_string()).collect(), revision: revision as i64 }
}

/// A person's bare name; a service as `service:<name>`.
fn principal_name(p: &Principal) -> String {
    match p.kind() {
        Kind::Person => p.name().to_string(),
        Kind::Service => p.to_string(),
    }
}

/// A principal by name: `*` is nobody in particular (None); `ada` or `person:ada` a person; `service:ci` a service.
pub fn principal_in(s: &str) -> Result<Option<Principal>, BoardError> {
    let s = s.trim();
    if s == "*" {
        return Ok(None);
    }
    if s.contains(':') {
        return Principal::parse(s).map(Some).map_err(|e| BoardError::field(format!("principal: {e}")));
    }
    Principal::person(s).map(Some).map_err(|e| BoardError::field(format!("principal: {e}")))
}

pub fn grant_in(g: &pb::Grant) -> Result<Grant, BoardError> {
    let principal = principal_in(&g.principal)?;
    let subject = match (principal, g.profile.as_str()) {
        (None, "") => Subject::Everyone,
        (None, _) => return Err(BoardError::field("grant: a profile needs its principal, not *")),
        (Some(p), "") => Subject::Principal(p),
        (Some(p), prof) => Subject::Profile(p, ProfileName::new(prof).map_err(|e| BoardError::field(format!("grant profile: {e}")))?),
    };
    if g.pattern.starts_with("direct/") || g.pattern == "direct" {
        return Err(BoardError::field(format!("grant pattern {:?}: direct channels are their members' only (§9.3)", g.pattern)));
    }
    let pattern = Pattern::parse(&g.pattern).map_err(|e| BoardError::field(format!("grant pattern: {e}")))?;
    let mut verbs = Verbs::NONE;
    for v in &g.verbs {
        let verb = Verb::parse(v).ok_or_else(|| BoardError::field(format!("grant verb {v:?}: read, post, label, claim, assign, sync or manage")))?;
        verbs = verbs.or(verb.into());
    }
    Ok(Grant::new(subject, pattern, verbs))
}

// ---------------------------------------------------------------- events

/// An event of the log on the wire, its body typed by its type (§8.2).
pub fn event(e: &board::Event) -> pb::Event {
    use board::events::types as t;
    use pb::event::Body;
    let d = &e.data;
    let body = match e.event_type.as_str() {
        t::CHANNEL_CREATED => {
            let name = d.get("channel").and_then(|c| c.as_str().map(str::to_string).or_else(|| c.get("name").and_then(|n| n.as_str()).map(str::to_string)));
            name.map(|name| Body::ChannelCreated(pb::Channel { direct: name.starts_with("direct/"), name, last_seq: 0, unread: 0, mentions: 0 }))
        }
        t::TASK_STATE => serde_json::from_value::<Item>(d.get("task").cloned().unwrap_or_default()).ok().map(|task| {
            let old = d.get("old_state").and_then(|s| s.as_str()).and_then(model::TaskState::parse).map(|s| state(s) as i32).unwrap_or(0);
            Body::TaskState(pb::TaskStateChange { task: Some(item(&task)), old_state: old, reason: d.get("reason").and_then(|r| r.as_str()).unwrap_or("").into() })
        }),
        t::SCHEMA_REGISTERED => Some(Body::Schema(pb::SchemaRegistered {
            name: d.get("name").and_then(|n| n.as_str()).unwrap_or("").into(),
            version: d.get("version").and_then(|v| v.as_i64()).unwrap_or(0) as i32,
        })),
        t::GRANT_CHANGED => {
            let g = d.get("grant").cloned().and_then(|g| serde_json::from_value::<Grant>(g).ok());
            let removed = d.get("removed").and_then(|r| r.as_bool()).unwrap_or(false);
            g.map(|g| {
                let mut w = grant(&g, e.revision);
                if removed {
                    w = pb::Grant { id: w.id, ..Default::default() };
                }
                Body::Grant(w)
            })
        }
        t::CLAIM_TAKEN | t::CLAIM_PROGRESS | t::CLAIM_RELEASED | t::CLAIM_EXPIRED => {
            d.get("claim").cloned().and_then(|c| serde_json::from_value::<model::Claim>(c).ok()).map(|c| Body::Claim(claim(&c)))
        }
        t::EDGE_ADDED | t::EDGE_REMOVED => d.get("edge").cloned().and_then(|x| serde_json::from_value::<board::Edge>(x).ok()).map(|x| Body::Edge(edge(&x))),
        t::WAKE_CREATED | t::WAKE_ACKED => board::Wake::from_event(e).map(|w| Body::Wake(wake(&w))),
        t::PRESENCE_CHANGED => serde_json::from_value::<board::PresenceInfo>(d.clone()).ok().map(|p| Body::Presence(presence(&p))),
        ty if t::is_item(ty) || ty.starts_with("mascc.board.task.") => e.item().map(|i| Body::Item(item(&i))),
        _ => None,
    };
    pb::Event {
        id: e.id.clone(),
        source: e.source.clone(),
        r#type: e.event_type.clone(),
        subject: e.subject.clone().unwrap_or_default(),
        time: e.time_ms,
        dataschema: e.dataschema.clone(),
        revision: e.revision as i64,
        cursor: e.cursor.to_string(),
        channel: e.channel.clone(),
        thread: e.thread.clone(),
        body,
    }
}

/// A wire filter (§8.5) as the board's.
pub fn filter_in(f: Option<&pb::EventFilter>) -> Result<board::Filter, BoardError> {
    let Some(f) = f else { return Ok(board::Filter::default()) };
    let names = |v: &[String]| -> Result<Vec<Actor>, BoardError> { v.iter().map(|s| actor_named(s)).collect() };
    Ok(board::Filter {
        channels: f.channels.clone(),
        threads: f.threads.clone(),
        types: f.types.clone(),
        to_me: f.to_me,
        labels: f.labels.clone(),
        task_states: f.task_states.iter().map(|s| state_in(*s)).collect::<Result<_, _>>()?,
        actors: names(&f.actors)?,
        authors: names(&f.authors)?,
        kinds: f.kinds.clone(),
    })
}

/// The filters of `Read` and `Threads` (§8.6) as the board's.
pub fn item_filter_in(labels: &[String], refs: &[String], authors: &[String], kinds: &[String]) -> Result<board::ItemFilter, BoardError> {
    Ok(board::ItemFilter {
        labels: labels.to_vec(),
        refs: refs.to_vec(),
        authors: authors.iter().map(|s| actor_named(s)).collect::<Result<_, _>>()?,
        kinds: kinds.to_vec(),
    })
}

/// Whether a board error is of this code.
pub fn is(e: &BoardError, code: Code) -> bool {
    e.code == code
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_round_trips_and_integers_stay_integers() {
        let v = serde_json::json!({"a": 3, "b": -2, "c": 1.5, "d": [true, null, "x"], "e": {"f": 0}});
        assert_eq!(value_to_json(&json_to_value(&v)), v);
        assert!(value_to_json(&json_to_value(&serde_json::json!(3))).is_u64());
    }

    #[test]
    fn actor_names() {
        assert_eq!(actor_named("ada").unwrap(), Actor::person("ada"));
        let a = actor_named("fx via ada").unwrap();
        assert_eq!(a.to_string(), "fx via ada");
        assert_eq!(actor_named("service:ci").unwrap().kind(), Kind::Service);
        assert!(actor_named("a b").is_err());
    }

    #[test]
    fn grants_round_trip() {
        let w = pb::Grant { principal: "ada".into(), profile: "fx".into(), pattern: "dev/".into(), verbs: vec!["read".into(), "post".into()], ..Default::default() };
        let g = grant_in(&w).unwrap();
        let back = grant(&g, 3);
        assert_eq!((back.principal.as_str(), back.profile.as_str(), back.pattern.as_str()), ("ada", "fx", "dev/"));
        assert_eq!(back.id, board::grant_id(&g));
        assert!(grant_in(&pb::Grant { pattern: "direct/a+b".into(), ..w.clone() }).is_err());
        assert!(grant_in(&pb::Grant { verbs: vec!["fly".into()], ..w }).is_err());
    }
}
