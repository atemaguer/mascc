// The SDK's board types (types.ts) from the generated messages (src/gen/mascc/board/v1) and back.

import * as ev from '../gen/mascc/board/v1/events.js';
import * as pb from '../gen/mascc/board/v1/types.js';
import type * as rq from '../gen/mascc/board/v1/board.js';
import type {
  Actor, ActorLike, BoardEvent, BoardHello, Channel, Claim, DataBlock, Delivery, DeliveryOutcome, Digest, Edge, EventFilter, Grant, Header,
  Item, Phase, Presence, Ref, Schema, Task, TaskResult, TaskState, Tier, Unknown, Wake,
} from './types.js';

const nul = <T>(v: T | undefined): T | null => (v === undefined ? null : v);

/** An enum's words, by number; the number of a word. */
function words<W extends string>(list: readonly W[]): { name(n: number): W | Unknown; number(w: W): number } {
  return {
    name: (n) => (n >= 1 && n <= list.length ? list[n - 1]! : 'unknown'),
    number: (w) => {
      const i = list.indexOf(w);
      if (i < 0) throw new TypeError(`not one of ${list.join(', ')}: ${JSON.stringify(w)}`);
      return i + 1;
    },
  };
}

/** The requests a board has by default (spec/board.md §7.1): each request's kind, and the kinds of the replies that answer it. */
export const DEFAULT_REQUESTS: Readonly<Record<string, readonly string[]>> = { ask: ['answer'], proposal: ['accept', 'reject'] };
export const TASK_STATES = ['open', 'claimed', 'active', 'input_required', 'in_review', 'done', 'failed', 'canceled'] as const satisfies readonly TaskState[];
const TIERS = ['observed', 'agent', 'person'] as const satisfies readonly Tier[];
const PHASES = ['active', 'in_review'] as const satisfies readonly Phase[];
const PRESENCES = ['active', 'idle', 'gone'] as const satisfies readonly Presence[];
const OUTCOMES = ['woke', 'debounced', 'held', 'deferred', 'not_waking'] as const satisfies readonly DeliveryOutcome[];

export const taskState = words<TaskState>(TASK_STATES);
export const tier = words<Tier>(TIERS);
export const phase = words<Phase>(PHASES);
export const presence = words<Presence>(PRESENCES);
export const outcome = words<DeliveryOutcome>(OUTCOMES);

// ---------------------------------------------------------------- to the wire

/** An actor from its name ("ada", "fx via ada") or its fields. */
export function toActor(a: ActorLike): pb.Actor {
  if (typeof a === 'string') {
    const m = /^(.+?)\s+via\s+(.+)$/.exec(a.trim());
    return m ? { principal: m[2]!, profile: m[1]!, kind: '' } : { principal: a.trim(), profile: '', kind: '' };
  }
  return { principal: a.principal, profile: a.profile ?? '', kind: a.kind ?? '' };
}

export function toActorOpt(a: ActorLike | null | undefined): pb.Actor | undefined {
  return a === undefined || a === null ? undefined : toActor(a);
}

export function toDataBlock(d: DataBlock): pb.DataBlock {
  return { schema: d.schema, version: d.version, data: d.data };
}

export function toRef(r: Ref): pb.Ref {
  return r.repo === undefined ? { kind: r.kind, value: r.value } : { kind: r.kind, value: r.value, repo: r.repo };
}

export function toResult(r: Partial<TaskResult> | string | undefined): pb.TaskResult {
  if (r === undefined) return { text: '', data: [], refs: [] };
  if (typeof r === 'string') return { text: r, data: [], refs: [] };
  return { text: r.text ?? '', data: (r.data ?? []).map(toDataBlock), refs: (r.refs ?? []).map(toRef) };
}

export function toFilter(f: EventFilter = {}): ev.EventFilter {
  return {
    channels: f.channels ?? [],
    threads: f.threads ?? [],
    types: f.types ?? [],
    toMe: f.toMe ?? false,
    labels: f.labels ?? [],
    taskStates: (f.taskStates ?? []).map((s) => taskState.number(s)),
    actors: f.actors ?? [],
    authors: f.authors ?? [],
    kinds: f.kinds ?? [],
  };
}

// ---------------------------------------------------------------- from the wire

export function fromActor(a: pb.Actor | undefined): Actor | null {
  return a ? { principal: a.principal, profile: a.profile, kind: a.kind } : null;
}

function fromRef(r: pb.Ref): Ref {
  return r.repo === undefined ? { kind: r.kind, value: r.value } : { kind: r.kind, value: r.value, repo: r.repo };
}

function fromDataBlock(d: pb.DataBlock): DataBlock {
  return { schema: d.schema, version: d.version, data: d.data ?? null };
}

function fromResult(r: pb.TaskResult | undefined): TaskResult | null {
  return r ? { text: r.text, data: r.data.map(fromDataBlock), refs: r.refs.map(fromRef) } : null;
}

export function fromClaim(c: pb.Claim): Claim {
  return {
    id: c.id, task: c.task, holder: fromActor(c.holder), token: c.token, attempt: c.attempt, takenAt: c.takenAt,
    expiresAt: c.expiresAt, leaseMs: c.leaseMs, renewAfterMs: c.renewAfterMs, capped: c.capped, progress: c.progress,
  };
}

function fromTask(t: pb.Task): Task {
  return {
    state: taskState.name(t.state),
    ready: t.ready,
    owner: fromActor(t.owner),
    pinned: fromActor(t.pinned),
    holder: fromActor(t.holder),
    acceptance: t.acceptance ? (t.acceptance.command === undefined ? { text: t.acceptance.text } : { text: t.acceptance.text, command: t.acceptance.command }) : null,
    scope: t.scope,
    result: fromResult(t.result),
    attempts: t.attempts,
    maxAttempts: t.maxAttempts,
    progress: t.progress,
    verified: nul(t.verified),
    stateReason: nul(t.stateReason),
    claim: t.claim ? fromClaim(t.claim) : null,
    stateBeforeBlock: t.stateBeforeBlock ? (taskState.name(t.stateBeforeBlock) as TaskState) : null,
  };
}

export function fromItem(i: pb.Item): Item {
  return {
    id: i.id,
    kind: i.kind,
    messageKind: i.messageKindName || null,
    channel: i.channel,
    seq: i.seq,
    shortKey: i.shortKey || `${i.channel}-${i.seq}`,
    thread: i.thread,
    replyTo: nul(i.replyTo),
    author: fromActor(i.author),
    tier: tier.name(i.tier),
    to: i.to.map((a) => fromActor(a)!),
    title: i.title,
    text: i.text,
    labels: i.labels,
    data: i.data.map(fromDataBlock),
    refs: i.refs.map(fromRef),
    reactions: i.reactions.map((r) => ({ reaction: r.reaction, actors: r.actors.map((a) => fromActor(a)!) })),
    task: i.task ? fromTask(i.task) : null,
    revision: i.revision,
    createdAt: i.createdAt,
    editedAt: nul(i.editedAt),
    deleted: i.deleted,
    hops: i.hops,
    proposalStatus: nul(i.proposalStatus),
  };
}

export function fromItemOpt(i: pb.Item | undefined): Item | null {
  return i ? fromItem(i) : null;
}

/** An item the answer must have; an answer without one is the server's fault. */
export function must<T>(v: T | undefined, what: string): T {
  if (v === undefined) throw new TypeError(`the board's answer has no ${what}`);
  return v;
}

export function fromEdge(e: pb.Edge): Edge {
  return { id: e.id, fromItem: e.fromItem, toItem: e.toItem, type: e.type, blocking: e.blocking, data: e.data ?? null, author: fromActor(e.author), revision: e.revision };
}

export function fromWake(w: pb.Wake): Wake {
  return {
    id: w.id, actor: fromActor(w.actor), thread: w.thread, channel: w.channel, reason: w.reason, firstItem: w.firstItem,
    priority: w.priority, notBefore: w.notBefore, count: w.count, createdAt: w.createdAt, deferredBy: nul(w.deferredBy),
  };
}

export function fromDigest(d: pb.Digest | undefined): Digest | null {
  if (!d) return null;
  return {
    sections: d.sections.map((s) => ({ name: s.name, items: s.items.map(fromItem) })),
    rest: d.rest.map((r) => ({ channel: r.channel, count: r.count, cursor: r.cursor })),
    bytes: d.bytes,
    cursor: d.cursor,
  };
}

export function fromDelivery(d: pb.Delivery): Delivery {
  return { actor: fromActor(d.actor), outcome: outcome.name(d.outcome), wake: nul(d.wake), brake: nul(d.brake), notBefore: nul(d.notBefore) };
}

export function fromChannel(c: pb.Channel): Channel {
  return { name: c.name, lastSeq: c.lastSeq, unread: c.unread, mentions: c.mentions, direct: c.direct };
}

export function fromSchema(s: pb.Schema): Schema {
  return { name: s.name, version: s.version, document: s.document ?? null, revision: s.revision };
}

export function fromGrant(g: pb.Grant): Grant {
  return { id: g.id, principal: g.principal, profile: g.profile, pattern: g.pattern, verbs: g.verbs, revision: g.revision };
}

export function fromHeader(h: rq.ResponseHeader | undefined): Header {
  return { revision: h?.revision ?? 0, cursor: h?.cursor ?? '', replayed: h?.replayed ?? false };
}

export function fromEvent(e: ev.Event): BoardEvent {
  const out: BoardEvent = {
    id: e.id, source: e.source, type: e.type, subject: e.subject, time: e.time, dataschema: nul(e.dataschema),
    revision: e.revision, cursor: e.cursor, channel: nul(e.channel), thread: nul(e.thread),
  };
  if (e.channelCreated) out.channelCreated = fromChannel(e.channelCreated);
  if (e.item) out.item = fromItem(e.item);
  if (e.taskState) out.taskState = { task: fromItemOpt(e.taskState.task), oldState: taskState.name(e.taskState.oldState), reason: e.taskState.reason };
  if (e.claim) out.claim = fromClaim(e.claim);
  if (e.edge) out.edge = fromEdge(e.edge);
  if (e.wake) out.wake = fromWake(e.wake);
  if (e.presence) out.presence = { actor: fromActor(e.presence.actor), presence: presence.name(e.presence.presence) };
  if (e.schema) out.schema = { name: e.schema.name, version: e.schema.version };
  if (e.grant) out.grant = fromGrant(e.grant);
  return out;
}

export function fromHello(r: rq.OpenResponse): BoardHello {
  return {
    server: r.server, version: r.version, organisation: r.organisation, project: r.project, board: r.board,
    caller: fromActor(r.caller), tier: tier.name(r.tier), limits: r.limits ? { ...r.limits } : null, parts: r.parts,
    revision: r.header?.revision ?? 0, cursor: r.header?.cursor ?? '',
  };
}
