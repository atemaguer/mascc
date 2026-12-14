//! The calls of part `tasks` (spec/board.md §5, §6: tasks, edges, plans, claims), over mascc-board's tasks and
//! claims. [`not_built`] is the error of a call whose part is not built (§11), for any part a server leaves out.

use crate::convert as cv;
use mascc_board::{Board, BoardError, Caller, ClaimRequest, ClaimTarget, Code, Renew, Result, TaskQuery, UnlinkBy, WriteOptions};
use mascc_proto::board::v1 as pb;

/// The part's name in `Open`'s `parts` (§1.3).
pub const PART: &str = "tasks";
/// Whether every call of the part is wired to the library.
pub const BUILT: bool = true;

/// The error of a call whose part is not built (§11).
pub fn not_built(part: &str, call: &str) -> BoardError {
    BoardError::new(Code::Unsupported, Some("not-built"), format!("{call}: the part `{part}` (spec/board.md §1.3) is not built in this server"))
}

fn key(k: &str) -> WriteOptions {
    WriteOptions { idempotency_key: (!k.is_empty()).then(|| k.to_string()), ..Default::default() }
}

fn rev(r: Option<i64>) -> Option<u64> {
    r.map(|r| r.max(0) as u64)
}

fn token(t: i64) -> u64 {
    t.max(0) as u64
}

pub fn create_task(b: &Board, c: &Caller, r: pb::CreateTaskRequest) -> Result<pb::CreateTaskResponse> {
    let d = cv::task_draft_in(r.task.as_ref())?;
    let (t, h) = b.create_task(c, &r.channel, &d, &key(&r.idempotency_key))?;
    Ok(pb::CreateTaskResponse { header: cv::header(&h), task: Some(cv::item(&t.task)), edges: t.edges.iter().map(cv::edge).collect() })
}

pub fn plan_tasks(b: &Board, c: &Caller, r: pb::PlanTasksRequest) -> Result<pb::PlanTasksResponse> {
    let tasks = r.tasks.iter().map(|t| Ok(mascc_board::PlannedTask { key: t.key.clone(), task: cv::task_draft_in(t.task.as_ref())? })).collect::<Result<Vec<_>>>()?;
    let edges = r.edges.iter().map(|e| mascc_board::PlannedEdge { from_item: e.from_item.clone(), to_item: e.to_item.clone(), edge_type: e.r#type.clone() }).collect();
    let p = mascc_board::PlanRequest { channel: r.channel, tasks, edges };
    let (out, h) = b.plan_tasks(c, &p, &key(&r.idempotency_key))?;
    Ok(pb::PlanTasksResponse {
        header: cv::header(&h),
        ids: out.ids.into_iter().collect(),
        tasks: out.tasks.iter().map(cv::item).collect(),
        edges: out.edges.iter().map(cv::edge).collect(),
    })
}

pub fn list_tasks(b: &Board, c: &Caller, r: pb::ListTasksRequest) -> Result<pb::ListTasksResponse> {
    let q = TaskQuery {
        channel: r.channel,
        states: r.states.iter().map(|s| cv::state_in(*s)).collect::<Result<_>>()?,
        owner: r.owner.as_deref().map(cv::actor_named).transpose()?,
        holder: r.holder.as_deref().map(cv::actor_named).transpose()?,
        labels: r.labels,
        before: r.before,
        limit: crate::core::clamp(r.limit.map(i64::from), 50, 1, 500) as usize,
    };
    let (tasks, more, h) = b.list_tasks(c, &q)?;
    Ok(pb::ListTasksResponse { header: cv::header(&h), tasks: tasks.iter().map(cv::item).collect(), more })
}

pub fn ready_tasks(b: &Board, c: &Caller, r: pb::ReadyTasksRequest) -> Result<pb::ReadyTasksResponse> {
    let limit = crate::core::clamp(r.limit.map(i64::from), 50, 1, 500) as usize;
    let (tasks, h) = b.ready_tasks(c, &r.channel, &r.labels, limit)?;
    Ok(pb::ReadyTasksResponse { header: cv::header(&h), tasks: tasks.iter().map(cv::item).collect() })
}

pub fn claim_task(b: &Board, c: &Caller, r: pb::ClaimTaskRequest) -> Result<pb::ClaimTaskResponse> {
    let target = match r.which {
        Some(pb::claim_task_request::Which::Task(t)) => ClaimTarget::Task(t),
        Some(pb::claim_task_request::Which::ReadyIn(ch)) => ClaimTarget::ReadyIn(ch),
        None => return Err(BoardError::field("which: a task, or ready_in a channel")),
    };
    let req = ClaimRequest { target, labels: r.labels, lease_ms: r.lease_ms, wait_ms: r.wait_ms };
    let (cl, h) = b.claim_task(c, &req, &key(&r.idempotency_key))?;
    Ok(pb::ClaimTaskResponse { header: cv::header(&h), task: Some(cv::item(&cl.task)), claim: Some(cv::claim(&cl.claim)) })
}

pub fn renew_claim(b: &Board, c: &Caller, r: pb::RenewClaimRequest) -> Result<pb::RenewClaimResponse> {
    let phase = match pb::Phase::try_from(r.phase) {
        Ok(pb::Phase::Active) => Some(mascc_board::TaskState::Active),
        Ok(pb::Phase::InReview) => Some(mascc_board::TaskState::InReview),
        _ => None,
    };
    let (rn, h) = b.renew_claim(c, &r.task, token(r.claim_token), &Renew { lease_ms: r.lease_ms, progress: r.progress, phase })?;
    Ok(pb::RenewClaimResponse { header: cv::header(&h), claim: Some(cv::claim(&rn.claim)), state: cv::state(rn.state) as i32 })
}

pub fn release_claim(b: &Board, c: &Caller, r: pb::ReleaseClaimRequest) -> Result<pb::ReleaseClaimResponse> {
    let hand_in = match pb::Phase::try_from(r.phase) {
        Ok(pb::Phase::InReview) => true,
        Ok(pb::Phase::Unspecified) => false,
        _ => return Err(BoardError::field("phase: in_review, or none")),
    };
    let (t, h) = if hand_in { b.hand_in(c, &r.task, token(r.claim_token), r.reason.as_deref()) } else { b.release_claim(c, &r.task, token(r.claim_token), r.reason.as_deref()) }?;
    Ok(pb::ReleaseClaimResponse { header: cv::header(&h), task: Some(cv::item(&t)) })
}

pub fn block_task(b: &Board, c: &Caller, r: pb::BlockTaskRequest) -> Result<pb::BlockTaskResponse> {
    let ask = match r.ask {
        None => None,
        Some(d) => Some(mascc_board::AskDraft {
            message_kind: Some(d.message_kind_name.clone()).filter(|k| !k.is_empty()),
            title: d.title,
            text: d.text,
            to: cv::actors_in(&d.to, "ask.to")?,
            labels: d.labels.into_iter().collect(),
            data: cv::blocks_in(&d.data)?,
            refs: cv::refs_in(&d.refs),
        }),
    };
    let (bl, h) = b.block_task(c, &r.task, token(r.claim_token), ask.as_ref(), r.lease_ms, &key(&r.idempotency_key))?;
    Ok(pb::BlockTaskResponse { header: cv::header(&h), task: Some(cv::item(&bl.task)), ask: bl.ask.as_ref().map(cv::item), deliveries: vec![] })
}

pub fn unblock_task(b: &Board, c: &Caller, r: pb::UnblockTaskRequest) -> Result<pb::UnblockTaskResponse> {
    let (t, h) = b.unblock_task(c, &r.task, token(r.claim_token))?;
    Ok(pb::UnblockTaskResponse { header: cv::header(&h), task: Some(cv::item(&t)) })
}

pub fn complete_task(b: &Board, c: &Caller, r: pb::CompleteTaskRequest) -> Result<pb::CompleteTaskResponse> {
    let result = cv::result_in(r.result.as_ref())?;
    let (s, h) = b.complete_task(c, &r.task, r.claim_token.map(token), &result, rev(r.if_revision))?;
    Ok(pb::CompleteTaskResponse { header: cv::header(&h), task: Some(cv::item(&s.task)), readied: s.readied })
}

pub fn fail_task(b: &Board, c: &Caller, r: pb::FailTaskRequest) -> Result<pb::FailTaskResponse> {
    let result = cv::result_in(r.result.as_ref())?;
    let (s, h) = b.fail_task(c, &r.task, r.claim_token.map(token), &result, rev(r.if_revision))?;
    Ok(pb::FailTaskResponse { header: cv::header(&h), task: Some(cv::item(&s.task)) })
}

pub fn cancel_task(b: &Board, c: &Caller, r: pb::CancelTaskRequest) -> Result<pb::CancelTaskResponse> {
    let (s, h) = b.cancel_task(c, &r.task, r.reason.as_deref(), rev(r.if_revision))?;
    Ok(pb::CancelTaskResponse { header: cv::header(&h), task: Some(cv::item(&s.task)) })
}

pub fn assign_task(b: &Board, c: &Caller, r: pb::AssignTaskRequest) -> Result<pb::AssignTaskResponse> {
    let a = cv::assign_in(&r)?;
    let (t, h) = b.assign_task(c, &r.task, &a, rev(r.if_revision))?;
    Ok(pb::AssignTaskResponse { header: cv::header(&h), task: Some(cv::item(&t)) })
}

pub fn link(b: &Board, c: &Caller, r: pb::LinkRequest) -> Result<pb::LinkResponse> {
    let data = r.data.as_ref().map(cv::struct_to_json);
    let ((e, existed), h) = b.link(c, &r.from_item, &r.to_item, &r.r#type, data, &key(&r.idempotency_key))?;
    Ok(pb::LinkResponse { header: cv::header(&h), edge: Some(cv::edge(&e)), existed })
}

pub fn unlink(b: &Board, c: &Caller, r: pb::UnlinkRequest) -> Result<pb::UnlinkResponse> {
    let which = match r.which {
        Some(pb::unlink_request::Which::Edge(id)) => UnlinkBy::Id(id),
        Some(pb::unlink_request::Which::Ends(e)) => UnlinkBy::Ends { from_item: e.from_item, to_item: e.to_item, edge_type: e.r#type },
        None => return Err(BoardError::field("which: an edge id, or its ends")),
    };
    let (u, h) = b.unlink(c, &which)?;
    Ok(pb::UnlinkResponse { header: cv::header(&h), edge: Some(cv::edge(&u.edge)), readied: u.readied })
}
