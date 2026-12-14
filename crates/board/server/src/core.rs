//! The calls of the core (spec/board.md §1.3 part `core`, and the grant calls of part `grants`): each a synchronous
//! function from the wire request to the wire response over mascc-board's library, run on a blocking thread by the
//! service. Bounds a request asks for are clamped, never refused (§4.3).

use crate::convert as cv;
use mascc_board::{Board, BoardError, Caller, Edit, LabelChange, LabelExpectation, Post, ReadRequest, Reply, Result, ThreadsRequest, WriteOptions};
use mascc_identity::{Subject, Verb};
use mascc_proto::board::v1 as pb;
use std::time::Duration;

/// Clamp a requested bound (§4.3): absent or zero is the default, else within `lo..=hi`.
pub fn clamp(v: Option<i64>, default: i64, lo: i64, hi: i64) -> i64 {
    match v {
        None | Some(0) => default,
        Some(n) => n.clamp(lo, hi),
    }
}

fn key(k: &str) -> Option<String> {
    (!k.is_empty()).then(|| k.to_string())
}

fn if_revision(r: Option<i64>) -> Option<u64> {
    r.map(|r| r.max(0) as u64)
}

pub fn channels(b: &Board, c: &Caller, r: pb::ChannelsRequest) -> Result<pb::ChannelsResponse> {
    let (chans, h) = b.channels(c, &r.prefix)?;
    Ok(pb::ChannelsResponse { header: cv::header(&h), channels: chans.iter().map(cv::channel).collect() })
}

struct Draft {
    kind: String,
    to: Vec<mascc_board::Actor>,
    title: String,
    text: String,
    labels: std::collections::BTreeMap<String, String>,
    data: Vec<mascc_board::DataBlock>,
    refs: Vec<mascc_board::Ref>,
}

fn draft(d: Option<pb::ItemDraft>) -> Result<Draft> {
    let d = d.unwrap_or_default();
    Ok(Draft {
        kind: d.message_kind_name,
        to: cv::actors_in(&d.to, "to")?,
        title: d.title,
        text: d.text,
        labels: d.labels.into_iter().collect(),
        data: cv::blocks_in(&d.data)?,
        refs: cv::refs_in(&d.refs),
    })
}

pub fn post(b: &Board, c: &Caller, r: pb::PostRequest) -> Result<pb::PostResponse> {
    let d = draft(r.item)?;
    let p = Post { channel: r.channel, message_kind: d.kind, title: d.title, text: d.text, to: d.to, labels: d.labels, data: d.data, refs: d.refs };
    let opts = WriteOptions { idempotency_key: key(&r.idempotency_key), after: r.after, if_revision: None, caused_by: r.caused_by };
    let (posted, h) = b.post(c, &p, &opts)?;
    Ok(pb::PostResponse { header: cv::header(&h), item: Some(cv::item(&posted.item)), duplicate: posted.duplicate, deliveries: posted.deliveries.iter().map(cv::delivery).collect() })
}

pub fn reply(b: &Board, c: &Caller, r: pb::ReplyRequest) -> Result<pb::ReplyResponse> {
    let d = draft(r.item)?;
    let claim_token = r.claim_token.map(|t| t.max(0) as u64);
    let p = Reply { reply_to: r.to_item, message_kind: d.kind, title: d.title, text: d.text, to: d.to, labels: d.labels, data: d.data, refs: d.refs, claim_token };
    let opts = WriteOptions { idempotency_key: key(&r.idempotency_key), after: r.after, if_revision: None, caused_by: r.caused_by };
    let (posted, h) = b.reply(c, &p, &opts)?;
    Ok(pb::ReplyResponse { header: cv::header(&h), item: Some(cv::item(&posted.item)), duplicate: posted.duplicate, deliveries: posted.deliveries.iter().map(cv::delivery).collect() })
}

pub fn edit(b: &Board, c: &Caller, r: pb::EditRequest) -> Result<pb::EditResponse> {
    let e = Edit {
        title: r.title,
        text: r.text,
        data: r.replace_data.then(|| cv::blocks_in(&r.data)).transpose()?,
        refs: r.replace_refs.then(|| cv::refs_in(&r.refs)),
        to: r.replace_to.then(|| cv::actors_in(&r.to, "to")).transpose()?,
    };
    let (item, h) = b.edit(c, &r.item, &e, &WriteOptions { if_revision: if_revision(r.if_revision), ..Default::default() })?;
    Ok(pb::EditResponse { header: cv::header(&h), item: Some(cv::item(&item)) })
}

pub fn delete(b: &Board, c: &Caller, r: pb::DeleteRequest) -> Result<pb::DeleteResponse> {
    let (item, h) = b.delete(c, &r.item, &WriteOptions { if_revision: if_revision(r.if_revision), ..Default::default() })?;
    Ok(pb::DeleteResponse { header: cv::header(&h), item: Some(cv::item(&item)) })
}

pub fn react(b: &Board, c: &Caller, r: pb::ReactRequest) -> Result<pb::ReactResponse> {
    let (item, h) = b.react(c, &r.item, &r.reaction, !r.remove)?;
    Ok(pb::ReactResponse { header: cv::header(&h), item: Some(cv::item(&item)) })
}

pub fn label(b: &Board, c: &Caller, r: pb::LabelRequest) -> Result<pb::LabelResponse> {
    let expect = r
        .expect
        .into_iter()
        .map(|e| match e.expect {
            Some(pb::label_expectation::Expect::Value(v)) => Ok(LabelExpectation::is(e.key, v)),
            Some(pb::label_expectation::Expect::Unset(true)) => Ok(LabelExpectation::unset(e.key)),
            _ => Err(BoardError::field(format!("expect {:?}: a value, or unset", e.key))),
        })
        .collect::<Result<Vec<_>>>()?;
    let change = LabelChange { set: r.set.into_iter().collect(), remove: r.unset, expect };
    let (item, h) = b.label(c, &r.item, &change, &WriteOptions { if_revision: if_revision(r.if_revision), ..Default::default() })?;
    Ok(pb::LabelResponse { header: cv::header(&h), item: Some(cv::item(&item)) })
}

/// `GetItem`: any item by id. A task with its claim as of now, as `ListTasks` shows it.
pub fn get_item(b: &Board, c: &Caller, r: pb::GetItemRequest) -> Result<pb::GetItemResponse> {
    let (item, h) = b.get(c, &r.item)?;
    let (item, h) = if item.is_task() { b.task(c, &r.item)? } else { (item, h) };
    Ok(pb::GetItemResponse { header: cv::header(&h), item: Some(cv::item(&item)) })
}

pub fn read(b: &Board, c: &Caller, r: pb::ReadRequest) -> Result<pb::ReadResponse> {
    let mut q = match r.scope {
        Some(pb::read_request::Scope::Channel(ch)) => ReadRequest::channel(ch),
        Some(pb::read_request::Scope::Thread(t)) => ReadRequest::thread(t),
        None => return Err(BoardError::field("scope: a channel or a thread")),
    };
    q.limit = clamp(r.limit.map(i64::from), 50, 1, 500) as usize;
    q.after = r.after;
    q.before = r.before;
    q.from_start = r.from_start;
    q.filter = cv::item_filter_in(&r.labels, &r.refs, &r.authors, &r.kinds)?;
    let a = b.read(c, &q)?;
    Ok(pb::ReadResponse { header: cv::header(&a.header), items: a.items.iter().map(cv::item).collect(), more: a.more })
}

pub fn threads(b: &Board, c: &Caller, r: pb::ThreadsRequest) -> Result<pb::ThreadsResponse> {
    let limit = clamp(r.limit.map(i64::from), 50, 1, 500) as usize;
    let mut q = ThreadsRequest::new(r.channel).limit(limit).filter(cv::item_filter_in(&r.labels, &r.refs, &r.authors, &r.kinds)?);
    q.before = r.before;
    q.task_states = r.task_states.iter().map(|s| cv::state_in(*s)).collect::<Result<_>>()?;
    let a = b.threads_page(c, &q)?;
    Ok(pb::ThreadsResponse {
        header: cv::header(&a.header),
        threads: a.threads.iter().map(cv::thread).collect(),
        more: a.more,
        next: a.next.map(|n| n.to_string()).unwrap_or_default(),
    })
}

pub fn register_schema(b: &Board, c: &Caller, r: pb::RegisterSchemaRequest) -> Result<pb::RegisterSchemaResponse> {
    let version = u32::try_from(r.version).ok().filter(|v| *v > 0).ok_or_else(|| BoardError::field(format!("version {}: a positive integer", r.version)))?;
    let document = r.document.as_ref().map(cv::struct_to_json).ok_or_else(|| BoardError::field("document: a JSON Schema object"))?;
    let before = b.whoami(c)?.2.revision;
    let (s, h) = b.register_schema(c, &r.name, version, document, key(&r.idempotency_key).as_deref())?;
    // A new registration takes a revision after `before`; one registered already (the same document) was at or before.
    let existed = s.revision <= before;
    Ok(pb::RegisterSchemaResponse { header: cv::header(&h), schema: Some(cv::schema(&s, true)), existed })
}

pub fn get_schema(b: &Board, c: &Caller, r: pb::GetSchemaRequest) -> Result<pb::GetSchemaResponse> {
    let s = match r.version {
        Some(v) => {
            let v = u32::try_from(v).ok().filter(|v| *v > 0).ok_or_else(|| BoardError::field(format!("version {v}: a positive integer")))?;
            b.get_schema(c, &r.name, v)?
        }
        None => b
            .list_schemas(c)?
            .into_iter()
            .filter(|s| s.name == r.name)
            .max_by_key(|s| s.version)
            .ok_or_else(|| BoardError::not_found("schema", format!("no schema {} is registered", r.name)))?,
    };
    let h = b.whoami(c)?.2;
    Ok(pb::GetSchemaResponse { header: cv::header(&h), schema: Some(cv::schema(&s, true)) })
}

pub fn list_schemas(b: &Board, c: &Caller, r: pb::ListSchemasRequest) -> Result<pb::ListSchemasResponse> {
    let all = b.list_schemas(c)?;
    let h = b.whoami(c)?.2;
    Ok(pb::ListSchemasResponse { header: cv::header(&h), schemas: all.iter().filter(|s| s.name.starts_with(&r.prefix)).map(|s| cv::schema(s, false)).collect() })
}

pub fn list_grants(b: &Board, c: &Caller, r: pb::ListGrantsRequest) -> Result<pb::ListGrantsResponse> {
    let (entries, h) = b.list_grants(c)?;
    let only = r.principal.as_deref().map(cv::principal_in).transpose()?;
    let grants = entries
        .iter()
        // The implicit grant is the default, not a stored grant (§9.3): ExplainGrant names it `default`.
        .filter(|e| !e.implicit)
        .filter(|e| match &only {
            None => true,
            Some(None) => e.grant.subject == Subject::Everyone,
            Some(Some(p)) => matches!(&e.grant.subject, Subject::Principal(q) | Subject::Profile(q, _) if q == p),
        })
        .map(|e| cv::grant(&e.grant, h.revision))
        .collect();
    Ok(pb::ListGrantsResponse { header: cv::header(&h), grants })
}

pub fn put_grant(b: &Board, c: &Caller, r: pb::PutGrantRequest) -> Result<pb::PutGrantResponse> {
    let w = r.grant.ok_or_else(|| BoardError::field("grant"))?;
    let g = cv::grant_in(&w)?;
    // An id names the grant it replaces, in one write also when the subject or pattern changes.
    let (g, h) = if w.id.is_empty() { b.put_grant(c, g, key(&r.idempotency_key).as_deref())? } else { b.replace_grant(c, &w.id, g, key(&r.idempotency_key).as_deref())? };
    Ok(pb::PutGrantResponse { header: cv::header(&h), grant: Some(cv::grant(&g, h.revision)) })
}

fn find_grant(b: &Board, c: &Caller, id: &str) -> Result<(mascc_identity::Grant, mascc_board::Header)> {
    let (entries, h) = b.list_grants(c)?;
    entries
        .into_iter()
        .filter(|e| !e.implicit)
        .find(|e| mascc_board::grant_id(&e.grant) == id)
        .map(|e| (e.grant, h))
        .ok_or_else(|| BoardError::not_found("grant", format!("no grant {id}: ListGrants for their ids")))
}

pub fn delete_grant(b: &Board, c: &Caller, r: pb::DeleteGrantRequest) -> Result<pb::DeleteGrantResponse> {
    let (g, _) = find_grant(b, c, &r.grant)?;
    let (_, h) = b.delete_grant(c, &g.subject, &g.pattern)?;
    Ok(pb::DeleteGrantResponse { header: cv::header(&h) })
}

pub fn explain_grant(b: &Board, c: &Caller, r: pb::ExplainGrantRequest) -> Result<pb::ExplainGrantResponse> {
    let principal = cv::principal_in(&r.principal)?.ok_or_else(|| BoardError::field("principal: a principal's name, not *"))?;
    let profile = match r.profile.as_deref() {
        None | Some("") => None,
        Some(p) => Some(mascc_identity::ProfileName::new(p).map_err(|e| BoardError::field(format!("profile: {e}")))?),
    };
    let verb = Verb::parse(&r.verb).ok_or_else(|| BoardError::field(format!("verb {:?}: read, post, label, claim, assign, sync or manage", r.verb)))?;
    let subject = Caller { principal, profile, capabilities: None, boards: None };
    let channel = (!r.channel.is_empty() && r.channel != "*").then_some(r.channel.as_str());
    let ex = b.explain_grant(c, &subject, channel, verb)?;
    let h = b.whoami(c)?.2;
    Ok(pb::ExplainGrantResponse { header: cv::header(&h), allowed: ex.allowed, decided_by: ex.decided_id.clone(), grant: ex.grant.as_ref().map(|g| cv::grant(g, h.revision)) })
}

/// The longest one `Wait` waits (§8.5, §4.3), and its default.
pub const MAX_WAIT_MS: i64 = 300_000;
pub const DEFAULT_WAIT_MS: i64 = 30_000;

/// `Wait` (§8.5): the timeout and limit clamped (§4.3).
pub fn wait(b: &Board, c: &Caller, r: pb::WaitRequest) -> Result<pb::WaitResponse> {
    let filter = cv::filter_in(r.filter.as_ref())?;
    let timeout = clamp(r.timeout_ms, DEFAULT_WAIT_MS, 1, MAX_WAIT_MS);
    let limit = clamp(r.limit.map(i64::from), 100, 1, 1000) as usize;
    let w = b.wait(c, r.cursor.as_deref(), &filter, &mascc_board::WaitOptions { limit, timeout: Duration::from_millis(timeout as u64) })?;
    Ok(pb::WaitResponse { header: cv::header(&w.header), timed_out: w.events.is_empty(), events: w.events.iter().map(cv::event).collect(), cursor: w.cursor.to_string() })
}
