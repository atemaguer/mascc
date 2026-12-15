//! The SDK's types as the messages of mascc.v1 (proto/mascc/v1, crate mascc-proto) and back: what the gRPC service
//! of `mascc serve` (crates/stig/server) answers with, and what the client backend ([`crate::client`]) decodes.
//!
//! Each `to_*` function makes a message of an SDK value, and each `from_*` the SDK value of a message. They are total
//! in both directions: an SDK value goes to a message and comes back equal (tests below), so the gRPC client returns
//! exactly what the in-process backend would. Open-ended JSON (a tool's input, a policy, a row's detail) is a
//! `google.protobuf.Value` or `Struct`: [`to_value`], [`from_value`].

use mascc_proto::v1 as pb;
use prost_types::value::Kind;
use serde_json::Value;

use crate::backend::TxnHandle;
use crate::error::{Error, ErrorCode, PolicyError};
use crate::types::*;

// ---------------------------------------------------------------- JSON

/// A JSON value as a `google.protobuf.Value`. Numbers are doubles there (as in JSON itself).
pub fn to_value(v: &Value) -> prost_types::Value {
    let kind = match v {
        Value::Null => Kind::NullValue(0),
        Value::Bool(b) => Kind::BoolValue(*b),
        Value::Number(n) => Kind::NumberValue(n.as_f64().unwrap_or(0.0)),
        Value::String(s) => Kind::StringValue(s.clone()),
        Value::Array(a) => Kind::ListValue(prost_types::ListValue { values: a.iter().map(to_value).collect() }),
        Value::Object(o) => Kind::StructValue(prost_types::Struct { fields: o.iter().map(|(k, v)| (k.clone(), to_value(v))).collect() }),
    };
    prost_types::Value { kind: Some(kind) }
}

/// A `google.protobuf.Value` as JSON. A whole number comes back as an integer (JSON makes no difference; serde does).
pub fn from_value(v: &prost_types::Value) -> Value {
    match &v.kind {
        None | Some(Kind::NullValue(_)) => Value::Null,
        Some(Kind::BoolValue(b)) => Value::Bool(*b),
        Some(Kind::NumberValue(n)) => {
            if n.fract() == 0.0 && n.abs() < 9.007_199_254_740_992e15 {
                Value::from(*n as i64)
            } else {
                serde_json::Number::from_f64(*n).map(Value::Number).unwrap_or(Value::Null)
            }
        }
        Some(Kind::StringValue(s)) => Value::String(s.clone()),
        Some(Kind::ListValue(l)) => Value::Array(l.values.iter().map(from_value).collect()),
        Some(Kind::StructValue(s)) => from_struct(s),
    }
}

/// A JSON object as a `google.protobuf.Struct` (None: not an object).
pub fn to_struct(v: &Value) -> Option<prost_types::Struct> {
    match to_value(v).kind {
        Some(Kind::StructValue(s)) => Some(s),
        _ => None,
    }
}

pub fn from_struct(s: &prost_types::Struct) -> Value {
    Value::Object(s.fields.iter().map(|(k, v)| (k.clone(), from_value(v))).collect())
}

fn lines_to(l: Option<Lines>) -> Option<pb::LineRange> {
    l.map(|(start, end)| pb::LineRange { start, end })
}

fn lines_from(l: &Option<pb::LineRange>) -> Option<Lines> {
    l.as_ref().map(|r| (r.start, r.end))
}

fn some_vec<T: Clone>(v: &[T]) -> Option<Vec<T>> {
    (!v.is_empty()).then(|| v.to_vec())
}

// ---------------------------------------------------------------- errors

/// An SDK error as the detail of a failed call.
pub fn to_error(e: &Error) -> pb::MasccError {
    let (code, message) = match e {
        Error::Mascc(m) => (m.code.as_str().to_string(), m.message.clone()),
        Error::Policy(p) => ("policy".to_string(), p.to_string()),
        Error::Internal(m) => ("internal".to_string(), m.clone()),
    };
    pb::MasccError { code, message, ..Default::default() }
}

/// The SDK error of a call's error detail: a `MasccError` code, a `PolicyError`, or an internal error naming the
/// protocol code (`conflict`, `lease-expired`, …).
pub fn from_error(e: &pb::MasccError) -> Error {
    match (e.code.as_str(), ErrorCode::parse(&e.code)) {
        (_, Some(c)) => Error::new(c, e.message.clone()),
        ("policy", _) => Error::Policy(PolicyError(e.message.clone())),
        (code, _) => Error::Internal(format!("mascc serve: {code}: {}", e.message)),
    }
}

// ---------------------------------------------------------------- handles and options

pub fn to_handle(t: &TxnHandle, id: Option<i64>) -> pb::TxnHandle {
    pb::TxnHandle { id, workspace_id: t.workspace_id.clone(), session: t.session.clone(), agent: t.agent.clone(), task: t.task.clone() }
}

/// The handle a message names: its fields, and the key they make ([`TxnHandle::key_of`]).
pub fn from_handle(t: &pb::TxnHandle) -> TxnHandle {
    TxnHandle::new(t.workspace_id.clone(), t.session.clone(), t.agent.clone(), t.task.clone())
}

pub fn to_observation(o: &Observation) -> pb::Observation {
    use pb::observation::Kind as K;
    let kind = match o {
        Observation::Read(r) => K::Read(pb::ReadObservation { path: r.path.clone(), lines: lines_to(r.lines), content: r.content.clone(), version_before: r.version_before.clone() }),
        Observation::Write(w) => K::Write(pb::WriteObservation {
            path: w.path.clone(),
            before: w.before.clone(),
            created: w.created,
            after: w.after.clone(),
            deleted: w.deleted,
            lines: lines_to(w.lines),
            old_lines: lines_to(w.old_lines),
            version_before: w.version_before.clone(),
            version_after: w.version_after.clone(),
            tool: w.tool.as_ref().map(|(name, input)| pb::ToolCall { name: name.clone(), input: Some(to_value(input)) }),
        }),
        Observation::Search(s) => K::Search(pb::SearchObservation { pattern: s.pattern.clone(), matches: s.matches.clone(), path: s.path.clone(), glob: s.glob }),
    };
    pb::Observation { kind: Some(kind) }
}

/// None: the message names no kind (a client newer than this server, or a bug).
pub fn from_observation(o: &pb::Observation) -> Option<Observation> {
    use pb::observation::Kind as K;
    Some(match o.kind.as_ref()? {
        K::Read(r) => Observation::Read(ReadObservation { path: r.path.clone(), lines: lines_from(&r.lines), content: r.content.clone(), version_before: r.version_before.clone() }),
        K::Write(w) => Observation::Write(WriteObservation {
            path: w.path.clone(),
            before: w.before.clone(),
            created: w.created,
            after: w.after.clone(),
            deleted: w.deleted,
            lines: lines_from(&w.lines),
            old_lines: lines_from(&w.old_lines),
            version_before: w.version_before.clone(),
            version_after: w.version_after.clone(),
            tool: w.tool.as_ref().map(|t| (t.name.clone(), t.input.as_ref().map(from_value).unwrap_or(Value::Null))),
        }),
        K::Search(s) => Observation::Search(SearchObservation { pattern: s.pattern.clone(), matches: s.matches.clone(), path: s.path.clone(), glob: s.glob }),
    })
}

// ---------------------------------------------------------------- warnings

fn to_warning(w: &Warning) -> pb::Warning {
    pb::Warning {
        kind: w.kind.clone(),
        severity: w.severity.clone(),
        path: w.path.clone(),
        symbol: w.symbol.clone(),
        facet: w.facet.clone(),
        source: Some(pb::Source { agent: w.from.agent.clone(), workspace: w.from.workspace.clone() }),
        text: w.text.clone(),
        relevant: w.relevant,
        created_at: w.created_at,
        read: w.read.as_ref().map(|r| pb::InvalidatedRead {
            path: r.path.clone(),
            symbol: r.symbol.clone(),
            via: r.via.clone(),
            lines: lines_to(r.lines),
            use_path: r.use_path.clone(),
            version_read: r.version_read.clone(),
            version_now: r.version_now.clone(),
        }),
        as_of: w.as_of,
        envelope: w.envelope.as_ref().map(|e| pb::Envelope {
            who: Some(pb::EnvelopeWho { agent: e.who.agent.clone(), user: e.who.user.clone(), workspace: e.who.workspace.clone(), branch: e.who.branch.clone(), host: e.who.host.clone(), work: e.who.work.clone() }),
            why: Some(pb::EnvelopeWhy { task: e.why.task.clone(), commit_message: e.why.commit_message.clone() }),
            state: e.state.clone(),
            active: e.active,
            why_you: e.why_you.iter().map(|t| pb::Touch { path: t.path.clone(), lines: lines_to(t.lines), how: t.how.clone(), word: t.word.clone() }).collect(),
            order: e.order.as_ref().map(|o| pb::Order { change: o.change, read: o.read, write: o.write, relation: o.relation.clone() }),
            merged: e.merged,
            blocks_landing: e.blocks_landing,
            todo: e.todo.clone(),
            not_on: e.not_on.clone(),
        }),
        hunks: w.hunks.iter().map(|h| pb::Hunk { path: h.path.clone(), header: h.header.clone(), lines: h.lines.clone() }).collect(),
        more_hunks: w.more_hunks as i64,
        delivery: w.delivery.clone(),
    }
}

fn from_warning(w: &pb::Warning) -> Warning {
    let from = w.source.as_ref().map(|s| Source { agent: s.agent.clone(), workspace: s.workspace.clone() }).unwrap_or_default();
    Warning {
        kind: w.kind.clone(),
        severity: w.severity.clone(),
        path: w.path.clone(),
        symbol: w.symbol.clone(),
        facet: w.facet.clone(),
        from,
        text: w.text.clone(),
        relevant: w.relevant,
        created_at: w.created_at,
        read: w.read.as_ref().map(|r| InvalidatedRead {
            path: r.path.clone(),
            symbol: r.symbol.clone(),
            via: r.via.clone(),
            lines: lines_from(&r.lines),
            use_path: r.use_path.clone(),
            version_read: r.version_read.clone(),
            version_now: r.version_now.clone(),
        }),
        as_of: w.as_of,
        envelope: w.envelope.as_ref().map(|e| {
            let who = e.who.clone().unwrap_or_default();
            let why = e.why.clone().unwrap_or_default();
            Envelope {
                who: EnvelopeWho { agent: who.agent, user: who.user, workspace: who.workspace, branch: who.branch, host: who.host, work: who.work },
                why: EnvelopeWhy { task: why.task, commit_message: why.commit_message },
                state: e.state.clone(),
                active: e.active,
                why_you: e.why_you.iter().map(|t| Touch { path: t.path.clone(), lines: lines_from(&t.lines), how: t.how.clone(), word: t.word.clone() }).collect(),
                order: e.order.as_ref().map(|o| Order { change: o.change, read: o.read, write: o.write, relation: o.relation.clone() }),
                merged: e.merged,
                blocks_landing: e.blocks_landing,
                todo: e.todo.clone(),
                not_on: e.not_on.clone(),
            }
        }),
        hunks: w.hunks.iter().map(|h| Hunk { path: h.path.clone(), header: h.header.clone(), lines: h.lines.clone() }).collect(),
        more_hunks: w.more_hunks.max(0) as usize,
        delivery: w.delivery.clone(),
    }
}

pub fn to_invalidations(w: &Warnings, header: Option<pb::ResponseHeader>) -> pb::InvalidationsResponse {
    pb::InvalidationsResponse { header, warnings: w.warnings.iter().map(to_warning).collect(), more: w.more as i64, as_of: w.as_of, held: w.held.clone(), no_commands: w.no_commands }
}

pub fn from_invalidations(r: &pb::InvalidationsResponse) -> Warnings {
    Warnings { warnings: r.warnings.iter().map(from_warning).collect(), more: r.more.max(0) as usize, as_of: r.as_of, held: r.held.clone(), no_commands: r.no_commands }
}

// ---------------------------------------------------------------- leases

pub fn to_lease(l: &Lease) -> pb::TxnLease {
    let state = match l.state {
        LeaseState::Active => pb::LeaseState::Active,
        LeaseState::Expired => pb::LeaseState::Expired,
        LeaseState::None => pb::LeaseState::None,
    };
    pb::TxnLease { state: state as i32, expires_at: l.expires_at, renewed_at: l.renewed_at }
}

pub fn from_lease(l: &pb::TxnLease) -> Lease {
    let state = match pb::LeaseState::try_from(l.state) {
        Ok(pb::LeaseState::Active) => LeaseState::Active,
        Ok(pb::LeaseState::Expired) => LeaseState::Expired,
        _ => LeaseState::None,
    };
    Lease { state, expires_at: l.expires_at, renewed_at: l.renewed_at }
}

// ---------------------------------------------------------------- uncommitted reads

pub fn to_read(r: &UncommittedRead, header: Option<pb::ResponseHeader>) -> pb::ReadResponse {
    pb::ReadResponse {
        header,
        target: r.target.clone(),
        kind: r.kind.clone(),
        path: r.path.clone(),
        peers: r
            .peers
            .iter()
            .map(|p| pb::PeerVersion {
                work: Some(pb::PeerWork { txn_id: p.work.txn_id, workspace: p.work.workspace.clone(), branch: p.work.branch.clone(), who: p.work.who.clone() }),
                green: p.green.as_ref().map(|g| pb::Green { at: g.at, command: g.command.clone(), after_last_change: g.after_last_change }),
                path: p.path.clone(),
                symbol: p.symbol.clone(),
                renamed_from: p.renamed_from.clone(),
                state: p.state.clone(),
                changed_at: p.changed_at,
                text: p.text.clone(),
                lines: lines_to(p.lines),
                file_text: p.file_text.clone(),
                version: p.version.clone(),
            })
            .collect(),
        text: r.text.clone(),
    }
}

pub fn from_read(r: &pb::ReadResponse) -> UncommittedRead {
    UncommittedRead {
        target: r.target.clone(),
        kind: r.kind.clone(),
        path: r.path.clone(),
        peers: r
            .peers
            .iter()
            .map(|p| {
                let w = p.work.clone().unwrap_or_default();
                PeerVersion {
                    work: PeerWork { txn_id: w.txn_id, workspace: w.workspace, branch: w.branch, who: w.who },
                    green: p.green.as_ref().map(|g| Green { at: g.at, command: g.command.clone(), after_last_change: g.after_last_change }),
                    path: p.path.clone(),
                    symbol: p.symbol.clone(),
                    renamed_from: p.renamed_from.clone(),
                    state: p.state.clone(),
                    changed_at: p.changed_at,
                    text: p.text.clone(),
                    lines: lines_from(&p.lines),
                    file_text: p.file_text.clone(),
                    version: p.version.clone(),
                }
            })
            .collect(),
        text: r.text.clone(),
    }
}

// ---------------------------------------------------------------- sync

const SKIP_REASONS: [(SyncSkipReason, pb::SyncSkipReason); 7] = [
    (SyncSkipReason::NotClean, pb::SyncSkipReason::NotClean),
    (SyncSkipReason::InProgressOp, pb::SyncSkipReason::InProgressOp),
    (SyncSkipReason::Budget, pb::SyncSkipReason::Budget),
    (SyncSkipReason::Policy, pb::SyncSkipReason::Policy),
    (SyncSkipReason::NoChange, pb::SyncSkipReason::NoChange),
    (SyncSkipReason::NotRelevant, pb::SyncSkipReason::NotRelevant),
    (SyncSkipReason::Failed, pb::SyncSkipReason::Failed),
];

pub fn to_sync(s: &SyncResult) -> pb::SyncResult {
    use pb::sync_result::Result as R;
    let result = match s {
        SyncResult::Merged { target, from, head, tip, fast_forward, files, landed, adapt, text, ms } => R::Merged(pb::SyncMerged {
            target: target.clone(),
            from: from.clone(),
            head: head.clone(),
            tip: tip.clone(),
            fast_forward: *fast_forward,
            files: files.clone(),
            landed: landed.iter().map(|l| pb::LandedWork { txn_id: l.txn_id, agent: l.agent.clone(), files: l.files.clone() }).collect(),
            adapt: adapt
                .iter()
                .map(|a| pb::AdaptItem {
                    symbol: a.symbol.clone(),
                    path: a.path.clone(),
                    change: a.change.clone(),
                    now: a.now.as_ref().map(|n| pb::AdaptNow { sig: n.sig.clone(), returns: n.returns.clone() }),
                    sites: a.sites.iter().map(|s| pb::AdaptSite { at: s.at.clone(), old: s.old }).collect(),
                    callers: a.callers.iter().flatten().map(|c| pb::AdaptCaller { path: c.path.clone(), line: c.line, text: c.text.clone() }).collect(),
                })
                .collect(),
            text: text.clone(),
            ms: *ms,
        }),
        SyncResult::Skipped { reason, target, files, detail, text, ms } => R::Skipped(pb::SyncSkipped {
            reason: SKIP_REASONS.iter().find(|(r, _)| r == reason).map(|(_, p)| *p as i32).unwrap_or(0),
            target: target.clone(),
            files: files.clone(),
            detail: detail.clone(),
            text: text.clone(),
            ms: *ms,
        }),
    };
    pb::SyncResult { result: Some(result) }
}

pub fn from_sync(s: &pb::SyncResult) -> Option<SyncResult> {
    use pb::sync_result::Result as R;
    Some(match s.result.as_ref()? {
        R::Merged(m) => SyncResult::Merged {
            target: m.target.clone(),
            from: m.from.clone(),
            head: m.head.clone(),
            tip: m.tip.clone(),
            fast_forward: m.fast_forward,
            files: m.files.clone(),
            landed: m.landed.iter().map(|l| LandedWork { txn_id: l.txn_id, agent: l.agent.clone(), files: l.files.clone() }).collect(),
            adapt: m
                .adapt
                .iter()
                .map(|a| AdaptItem {
                    symbol: a.symbol.clone(),
                    path: a.path.clone(),
                    change: a.change.clone(),
                    now: a.now.as_ref().map(|n| AdaptNow { sig: n.sig.clone(), returns: n.returns.clone() }),
                    sites: a.sites.iter().map(|s| AdaptSite { at: s.at.clone(), old: s.old }).collect(),
                    callers: some_vec(&a.callers.iter().map(|c| AdaptCaller { path: c.path.clone(), line: c.line, text: c.text.clone() }).collect::<Vec<_>>()),
                })
                .collect(),
            text: m.text.clone(),
            ms: m.ms,
        },
        R::Skipped(k) => SyncResult::Skipped {
            reason: SKIP_REASONS.iter().find(|(_, p)| *p as i32 == k.reason).map(|(r, _)| *r).unwrap_or(SyncSkipReason::Failed),
            target: k.target.clone(),
            files: k.files.clone(),
            detail: k.detail.clone(),
            text: k.text.clone(),
            ms: k.ms,
        },
    })
}

// ---------------------------------------------------------------- findings

pub fn to_finding(f: &Finding) -> pb::Finding {
    pb::Finding {
        kind: f.kind.clone(),
        severity: f.severity.clone(),
        txn_id: f.txn_id,
        path: f.path.clone(),
        lines: lines_to(f.lines),
        other_lines: lines_to(f.other_lines),
        precision: f.precision.clone(),
        live: f.live,
        other: f.other.as_ref().map(|o| pb::FindingOther { commits: o.commits.clone().unwrap_or_default(), txn_id: o.txn_id, session_id: o.session_id.clone(), workspace: o.workspace.clone() }),
        message: f.message.clone(),
        symbols: f.symbols.clone().unwrap_or_default(),
        def_path: f.def_path.clone(),
        callers: f.callers.iter().flatten().map(|c| pb::Caller { path: c.path.clone(), line: c.line, text: c.text.clone() }).collect(),
        direction: f.direction.clone(),
        violation: f.violation.clone(),
        level: f.level.clone(),
        diff: f.diff.clone().unwrap_or_default(),
    }
}

pub fn from_finding(f: &pb::Finding) -> Finding {
    Finding {
        kind: f.kind.clone(),
        severity: f.severity.clone(),
        txn_id: f.txn_id,
        path: f.path.clone(),
        lines: lines_from(&f.lines),
        other_lines: lines_from(&f.other_lines),
        precision: f.precision.clone(),
        live: f.live,
        other: f.other.as_ref().map(|o| FindingOther { commits: some_vec(&o.commits), txn_id: o.txn_id, session_id: o.session_id.clone(), workspace: o.workspace.clone() }),
        message: f.message.clone(),
        symbols: some_vec(&f.symbols),
        def_path: f.def_path.clone(),
        callers: some_vec(&f.callers.iter().map(|c| Caller { path: c.path.clone(), line: c.line, text: c.text.clone() }).collect::<Vec<_>>()),
        direction: f.direction.clone(),
        violation: f.violation.clone(),
        level: f.level.clone(),
        diff: some_vec(&f.diff),
    }
}

// ---------------------------------------------------------------- landings

const OUTCOMES: [(LandOutcome, pb::LandOutcome); 5] = [
    (LandOutcome::Landed, pb::LandOutcome::Landed),
    (LandOutcome::Rejected, pb::LandOutcome::Rejected),
    (LandOutcome::WouldLand, pb::LandOutcome::WouldLand),
    (LandOutcome::Deferred, pb::LandOutcome::Deferred),
    (LandOutcome::Partial, pb::LandOutcome::Partial),
];

fn str_of(v: &Value, k: &str) -> Option<String> {
    v.get(k).and_then(Value::as_str).map(str::to_string)
}

fn to_foreign(v: &Value) -> pb::ForeignBase {
    pb::ForeignBase {
        base: str_of(v, "base").unwrap_or_default(),
        commits: v
            .get("commits")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|c| pb::ForeignCommit { sha: str_of(c, "sha").unwrap_or_default(), subject: str_of(c, "subject").unwrap_or_default() })
            .collect(),
        from: str_of(v, "from"),
    }
}

fn from_foreign(f: &pb::ForeignBase) -> Value {
    serde_json::json!({
        "base": f.base,
        "commits": f.commits.iter().map(|c| serde_json::json!({ "sha": c.sha, "subject": c.subject })).collect::<Vec<_>>(),
        "from": f.from,
    })
}

pub fn to_land(r: &LandResult) -> pb::LandResult {
    pb::LandResult {
        txn_id: r.txn_id,
        branch: r.branch.clone(),
        target: r.target.clone(),
        result: OUTCOMES.iter().find(|(o, _)| *o == r.result).map(|(_, p)| *p as i32).unwrap_or(0),
        reason: r.reason.clone(),
        summary: r.summary.clone(),
        blocking: r.blocking.iter().map(to_finding).collect(),
        below_threshold: r.below_threshold as i64,
        checks: r
            .checks
            .iter()
            .map(|c| pb::CheckRun { command: c.command.clone(), source: c.source.clone(), ok: c.ok, code: c.code, ms: c.ms, timed_out: c.timed_out, output: c.output.clone() })
            .collect(),
        attempts: r.attempts,
        target_tip: r.target_tip.clone(),
        candidate: r.candidate.clone(),
        notified: r.notified,
        resolved: r.resolved.clone(),
        waits_for: r.waits_for.clone(),
        reserved: r.reserved.clone(),
        landed_checkpoints: r.landed_checkpoints.clone(),
        held: r.held.iter().map(|h| pb::Held { commit: h.commit.clone(), subject: h.subject.clone(), why: h.why.clone() }).collect(),
        validated_at: r.validated_at.clone(),
        read_version: r.read_version.as_ref().map(|v| pb::ReadVersion { lines_checked: v.lines_checked, uses: v.uses }),
        adopted: r.adopted.clone(),
        foreign_base: r.foreign_base.as_ref().map(to_foreign),
        prepared: r.prepared.as_ref().map(|p| pb::PreparedInfo { base: p.base.clone(), moved: p.moved }),
        reads_recorded: r.reads_recorded,
        already_landed: r.already_landed.as_ref().map(|a| pb::AlreadyLanded { by: a.by.clone(), at: a.at, commit: a.commit.clone() }),
    }
}

pub fn from_land(r: &pb::LandResult) -> LandResult {
    LandResult {
        txn_id: r.txn_id,
        branch: r.branch.clone(),
        target: r.target.clone(),
        result: OUTCOMES.iter().find(|(_, p)| *p as i32 == r.result).map(|(o, _)| *o).unwrap_or(LandOutcome::Rejected),
        reason: r.reason.clone(),
        summary: r.summary.clone(),
        blocking: r.blocking.iter().map(from_finding).collect(),
        below_threshold: r.below_threshold.max(0) as usize,
        checks: r
            .checks
            .iter()
            .map(|c| CheckRun { command: c.command.clone(), source: c.source.clone(), ok: c.ok, code: c.code, ms: c.ms, timed_out: c.timed_out, output: c.output.clone() })
            .collect(),
        attempts: r.attempts,
        target_tip: r.target_tip.clone(),
        candidate: r.candidate.clone(),
        notified: r.notified,
        resolved: r.resolved.clone(),
        waits_for: r.waits_for.clone(),
        reserved: r.reserved.clone(),
        landed_checkpoints: r.landed_checkpoints.clone(),
        held: r.held.iter().map(|h| Held { commit: h.commit.clone(), subject: h.subject.clone(), why: h.why.clone() }).collect(),
        validated_at: r.validated_at.clone(),
        read_version: r.read_version.as_ref().map(|v| ReadVersion { lines_checked: v.lines_checked, uses: v.uses }),
        adopted: r.adopted.clone(),
        foreign_base: r.foreign_base.as_ref().map(from_foreign),
        prepared: r.prepared.as_ref().map(|p| PreparedInfo { base: p.base.clone(), moved: p.moved }),
        reads_recorded: r.reads_recorded,
        already_landed: r.already_landed.as_ref().map(|a| AlreadyLanded { by: a.by.clone(), at: a.at, commit: a.commit.clone() }),
    }
}

pub fn to_prepare(r: &PrepareResult, header: Option<pb::ResponseHeader>) -> pb::PrepareResponse {
    pb::PrepareResponse {
        header,
        txn_id: r.id,
        prepared: r.prepared,
        target: r.target.clone(),
        base: r.base.clone(),
        blocking: r.blocking.iter().map(to_finding).collect(),
        findings: r.findings.iter().map(to_finding).collect(),
        reads_recorded: r.reads_recorded,
        summary: r.summary.clone(),
    }
}

pub fn from_prepare(r: &pb::PrepareResponse) -> PrepareResult {
    PrepareResult {
        id: r.txn_id,
        prepared: r.prepared,
        target: r.target.clone(),
        summary: r.summary.clone(),
        base: r.base.clone(),
        blocking: r.blocking.iter().map(from_finding).collect(),
        findings: r.findings.iter().map(from_finding).collect(),
        reads_recorded: r.reads_recorded,
    }
}

pub fn to_abort(r: &AbortResult, header: Option<pb::ResponseHeader>) -> pb::AbortResponse {
    pb::AbortResponse { header, txn_id: r.id, released: r.released, readers_warned: r.readers_warned.clone() }
}

pub fn from_abort(r: &pb::AbortResponse) -> AbortResult {
    AbortResult { id: r.txn_id, released: r.released, readers_warned: r.readers_warned.clone() }
}

/// A workspace as the wire carries it.
pub fn to_workspace(w: &Workspace) -> pb::Workspace {
    pb::Workspace { id: w.id.clone(), repository: w.repository.clone(), kind: w.kind.clone(), machine: w.machine.clone(), locator: w.locator.clone(), target: None, user: None }
}

/// A workspace from the wire.
pub fn from_workspace(w: &pb::Workspace) -> Workspace {
    Workspace { id: w.id.clone(), repository: w.repository.clone(), kind: w.kind.clone(), machine: w.machine.clone(), locator: w.locator.clone() }
}

// ---------------------------------------------------------------- the event stream

/// An `Event` of the `Events` stream as its JSON form (the one `mascc events --json` prints).
pub fn from_stream_event(e: &pb::Event) -> Value {
    use serde_json::{json, Map};
    let mut o = Map::new();
    o.insert("revision".into(), json!(e.revision));
    o.insert("kind".into(), json!(e.kind));
    o.insert("ts".into(), json!(e.ts));
    o.insert(
        "work".into(),
        e.work.as_ref().map(|w| json!({
            "txn": w.txn, "session": w.session, "agent": w.agent, "owner": w.owner, "workspace": w.workspace,
            "workspaceName": w.workspace_name, "branch": w.branch, "task": w.task,
        })).unwrap_or(Value::Null),
    );
    if let Some(Value::Object(f)) = e.fields.as_ref().map(from_struct) {
        o.extend(f);
    }
    use pb::event::Body;
    match &e.body {
        Some(Body::Attention(a)) => {
            let files: Vec<Value> = a
                .files
                .iter()
                .map(|f| {
                    let mut t = Map::new();
                    t.insert("path".into(), json!(f.path));
                    t.insert("lines".into(), if f.whole { Value::Null } else { json!(f.lines.iter().map(|l| [l.start, l.end]).collect::<Vec<_>>()) });
                    if !f.symbols.is_empty() {
                        t.insert("symbols".into(), json!(f.symbols));
                    }
                    Value::Object(t)
                })
                .collect();
            o.insert("files".into(), Value::Array(files));
            o.insert("calls".into(), json!(a.calls));
            o.insert("fromRevision".into(), json!(a.from_revision));
        }
        Some(Body::Warned(w)) => {
            o.insert(
                "warning".into(),
                json!({
                    "id": w.id, "kind": w.kind, "severity": w.severity, "path": w.path, "sentence": w.sentence, "session": w.session,
                    "sourceTxn": w.source_txn, "finding": w.finding.as_ref().map(from_value), "envelope": w.envelope.as_ref().map(from_value),
                }),
            );
        }
        Some(Body::Outcome(x)) => {
            for (k, v) in [
                ("result", json!(x.result)),
                ("target", json!(x.target)),
                ("candidate", json!(x.candidate)),
                ("files", json!(x.files)),
                ("checks", json!(x.checks.iter().map(|c| json!({ "command": c.command, "source": c.source, "ok": c.ok, "ms": c.ms })).collect::<Vec<_>>())),
                ("summary", json!(x.summary)),
                ("findings", json!(x.findings.iter().map(|f| json!({ "kind": f.kind, "severity": f.severity, "path": f.path, "message": f.message })).collect::<Vec<_>>())),
                ("reason", json!(x.reason)),
                ("targetTip", json!(x.target_tip)),
            ] {
                o.insert(k.into(), v);
            }
        }
        None => {}
    }
    Value::Object(o)
}

#[cfg(test)]
mod tests {
    use super::*;
    use prost::Message;
    use serde_json::json;
    use std::collections::{BTreeMap, BTreeSet};

    /// The JSON names of every field of every message of mascc.v1, from the descriptors protoc wrote.
    fn json_names() -> BTreeMap<String, BTreeSet<String>> {
        let set = prost_types::FileDescriptorSet::decode(mascc_proto::FILE_DESCRIPTOR_SET).unwrap();
        let mut out = BTreeMap::new();
        fn walk(prefix: &str, m: &prost_types::DescriptorProto, out: &mut BTreeMap<String, BTreeSet<String>>) {
            let name = format!("{prefix}{}", m.name());
            out.insert(name.clone(), m.field.iter().map(|f| f.json_name().to_string()).collect());
            for n in &m.nested_type {
                walk(&format!("{name}."), n, out);
            }
        }
        for f in &set.file {
            for m in &f.message_type {
                walk("", m, &mut out);
            }
        }
        out
    }

    /// Every key of `v` (an SDK value's serde JSON, camelCase) is a JSON name of `message`, except the ones whose
    /// shape differs on purpose (spec/grpc.md, "JSON names").
    fn keys_are_json_names(message: &str, v: &Value, except: &[&str]) {
        let names = json_names();
        let have = names.get(message).unwrap_or_else(|| panic!("no message {message}"));
        for k in v.as_object().unwrap().keys() {
            if !except.contains(&k.as_str()) {
                assert!(have.contains(k), "{message} has no field with the JSON name {k:?}: {have:?}");
            }
        }
    }

    fn finding() -> Finding {
        serde_json::from_value(json!({
            "kind": "stale_read", "severity": "high", "txnId": 3, "path": "src/a.py", "lines": [1, 4], "otherLines": null,
            "precision": "symbol", "live": false, "other": { "txnId": 2, "commits": ["abc"] }, "message": "m",
            "symbols": ["foo"], "callers": [{ "path": "b.py", "line": 2, "text": "foo()" }], "level": "error", "diff": ["-a", "+b"]
        }))
        .unwrap()
    }

    #[test]
    fn values_round_trip() {
        let v = json!({ "a": [1, 2.5, "x", null, true], "b": { "c": -3 } });
        assert_eq!(from_value(&to_value(&v)), v);
        assert_eq!(from_struct(&to_struct(&v).unwrap()), v);
        assert!(to_struct(&json!([1])).is_none());
    }

    #[test]
    fn observations_round_trip() {
        let os = [
            Observation::Read(ReadObservation { path: "a".into(), lines: Some((1, 3)), content: Some("x".into()), version_before: None }),
            Observation::Write(WriteObservation { path: "a".into(), created: true, after: Some("y".into()), tool: Some(("Edit".into(), json!({ "file_path": "a" }))), ..Default::default() }),
            Observation::Write(WriteObservation { path: "a".into(), before: Some("x".into()), deleted: true, lines: Some((2, 1)), old_lines: Some((2, 2)), ..Default::default() }),
            Observation::Search(SearchObservation { pattern: "foo".into(), matches: vec!["a".into()], path: Some("src".into()), glob: false }),
        ];
        for o in os {
            let m = to_observation(&o);
            let back = from_observation(&pb::Observation::decode(m.encode_to_vec().as_slice()).unwrap()).unwrap();
            assert_eq!(back, o);
        }
        assert_eq!(from_observation(&pb::Observation { kind: None }), None);
    }

    #[test]
    fn results_round_trip() {
        let f = finding();
        assert_eq!(from_finding(&to_finding(&f)), f);
        let w = Warning {
            kind: "stale_read".into(),
            severity: "high".into(),
            path: Some("a".into()),
            symbol: Some("foo".into()),
            facet: None,
            from: Source { agent: Some("alice".into()), workspace: None },
            text: "t".into(),
            relevant: true,
            created_at: 5,
            read: Some(InvalidatedRead { path: "a".into(), symbol: None, via: "read".into(), lines: Some((1, 2)), use_path: None, version_read: Some("v".into()), version_now: None }),
            as_of: Some(9),
            envelope: Some(Envelope {
                who: EnvelopeWho { agent: Some("bob".into()), user: Some("ann".into()), workspace: Some("wt-b".into()), branch: Some("b".into()), host: Some("ha".into()), work: Some("ha:7".into()) },
                why: EnvelopeWhy { task: Some("docs".into()), commit_message: None },
                state: Some("uncommitted".into()),
                active: Some(true),
                why_you: vec![Touch { path: "README.md".into(), lines: Some((5, 5)), how: "uses".into(), word: Some("install".into()) }],
                order: Some(Order { change: Some(9), read: None, write: Some(7), relation: "after-write".into() }),
                merged: Some(false),
                blocks_landing: Some(false),
                todo: Some("see".into()),
                not_on: Some("main".into()),
            }),
            hunks: vec![Hunk { path: "a".into(), header: "@@ -1,1 +1,1 @@".into(), lines: vec!["-x".into(), "+y".into()] }],
            more_hunks: 2,
            delivery: "interrupt".into(),
        };
        let ws = Warnings { warnings: vec![w], more: 2, as_of: Some(9), held: Some("- 2 more warnings held".into()), no_commands: false };
        assert_eq!(from_invalidations(&to_invalidations(&ws, None)), ws);
        let land: LandResult = serde_json::from_value(json!({
            "txnId": 3, "branch": "b", "target": "main", "result": "would-land", "reason": null, "blocking": [finding()],
            "belowThreshold": 1, "checks": [{ "command": "true", "source": "policy", "ok": true, "code": 0, "ms": 4, "output": "" }],
            "attempts": 1, "targetTip": "t", "candidate": null, "notified": 0, "resolved": [], "waitsFor": [4], "reserved": [],
            "landedCheckpoints": [], "held": [{ "commit": "c", "subject": "s", "why": "w" }], "validatedAt": ["t"],
            "readVersion": { "linesChecked": 3, "uses": 1 }, "foreignBase": { "base": "x", "commits": [{ "sha": "s", "subject": "u" }], "from": null },
            "prepared": { "base": "t", "moved": false }
        }))
        .unwrap();
        assert_eq!(from_land(&to_land(&land)), land);
        for s in [
            SyncResult::Skipped { reason: SyncSkipReason::NotRelevant, target: Some("main".into()), files: vec![], detail: "d".into(), text: None, ms: 1 },
            SyncResult::Merged {
                target: "main".into(),
                from: "a".into(),
                head: "b".into(),
                tip: "c".into(),
                fast_forward: false,
                files: vec!["x".into()],
                landed: vec![LandedWork { txn_id: 1, agent: "bob".into(), files: vec!["x".into()] }],
                adapt: vec![AdaptItem {
                    symbol: "foo".into(),
                    path: "x".into(),
                    change: "signature".into(),
                    now: Some(AdaptNow { sig: "foo(a, b)".into(), returns: None }),
                    sites: vec![AdaptSite { at: "y:3".into(), old: Some(true) }],
                    callers: Some(vec![AdaptCaller { path: "z".into(), line: 1, text: "foo(1)".into() }]),
                }],
                text: "t".into(),
                ms: 3,
            },
        ] {
            assert_eq!(from_sync(&to_sync(&s)).unwrap(), s);
        }
        let l = Lease { state: LeaseState::Expired, expires_at: Some(1), renewed_at: None };
        assert_eq!(from_lease(&to_lease(&l)), l);
        let a = AbortResult { id: 1, released: true, readers_warned: vec![2] };
        assert_eq!(from_abort(&to_abort(&a, None)), a);
        let p = PrepareResult { id: 1, prepared: false, target: "main".into(), summary: String::new(), base: None, blocking: vec![finding()], findings: vec![], reads_recorded: None };
        assert_eq!(from_prepare(&to_prepare(&p, None)), p);
    }

    /// The proto3 JSON names are the SDK types' serde names, except where spec/grpc.md ("JSON names") says the
    /// shapes differ.
    #[test]
    fn json_names_are_the_sdk_types_serde_names() {
        keys_are_json_names("Finding", &serde_json::to_value(finding()).unwrap(), &[]);
        let land = serde_json::to_value(from_land(&pb::LandResult {
            read_version: Some(Default::default()),
            prepared: Some(Default::default()),
            adopted: Some("x".into()),
            foreign_base: Some(Default::default()),
            already_landed: Some(Default::default()),
            ..Default::default()
        }))
        .unwrap();
        keys_are_json_names("LandResult", &land, &[]);
        let w = serde_json::to_value(from_invalidations(&pb::InvalidationsResponse {
            warnings: vec![pb::Warning { read: Some(Default::default()), symbol: Some("s".into()), facet: Some("f".into()), as_of: Some(1), ..Default::default() }],
            as_of: Some(1),
            ..Default::default()
        }))
        .unwrap();
        keys_are_json_names("InvalidationsResponse", &w, &[]);
        keys_are_json_names("Warning", &w["warnings"][0], &[]);
        keys_are_json_names("InvalidatedRead", &w["warnings"][0]["read"], &[]);
        // prepare and abort: `txnId` in both (the SDK's Rust field is `id`).
        let p = serde_json::to_value(PrepareResult { id: 1, prepared: true, target: "m".into(), summary: String::new(), base: None, blocking: vec![], findings: vec![], reads_recorded: None }).unwrap();
        keys_are_json_names("PrepareResponse", &p, &["id"]);
        let a = serde_json::to_value(AbortResult { id: 1, released: true, readers_warned: vec![] }).unwrap();
        keys_are_json_names("AbortResponse", &a, &["id"]);
        let l = serde_json::to_value(Lease { state: LeaseState::Active, expires_at: Some(1), renewed_at: Some(1) }).unwrap();
        keys_are_json_names("TxnLease", &l, &[]);
        // The sync result's `result` is the oneof's case here.
        let s = serde_json::to_value(SyncResult::Skipped { reason: SyncSkipReason::Budget, target: None, files: vec![], detail: String::new(), text: None, ms: 0 }).unwrap();
        keys_are_json_names("SyncSkipped", &s, &["result"]);
        // Observations: `kind` is the oneof's case here; `before: null` / `after: null` are `created` / `deleted`.
        let o = serde_json::to_value(Observation::Write(WriteObservation { path: "a".into(), before: Some("x".into()), after: Some("y".into()), lines: Some((1, 1)), old_lines: Some((1, 1)), version_before: Some("v".into()), version_after: Some("w".into()), tool: Some(("Edit".into(), json!({}))), ..Default::default() })).unwrap();
        keys_are_json_names("WriteObservation", &o, &["kind"]);
        let peers = json!({ "txnId": 1, "workspace": "w", "branch": null, "who": "x" });
        keys_are_json_names("PeerWork", &peers, &[]);
    }
}


