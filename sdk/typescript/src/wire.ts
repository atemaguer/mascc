// The SDK's types as the messages of mascc.v1 (proto/mascc/v1; the generated code is in src/gen) and back, and the
// error detail of a failed call (spec/grpc.md "Errors").
//
// The public types keep the JSON shapes the SDK has always had (src/types.ts): the field names are the proto3 JSON
// names (camelCase, the wire's), and where the proto3 form differs (spec/grpc.md "JSON names") this file converts:
// line ranges are [start, end], the observation and sync-result unions have `kind` and `result`, enums are their old
// strings ('would-land', 'not_clean', 'active'), `before: null` and `after: null` are `created` and `deleted`, an
// absent optional field is null where the type says `| null`, and an empty list the type marks optional is left out.
// crates/stig/sdk src/wire.rs does the same for Rust; the two give the same objects.

import type { Metadata, ServiceError } from '@grpc/grpc-js';
import { MasccError, PolicyError } from './errors.js';
import { Status as RpcStatus } from './gen/google/rpc/status.js';
import { MasccError as PbError } from './gen/mascc/v1/error.js';
import type * as pb from './gen/mascc/v1/mascc.js';
import * as txn from './gen/mascc/v1/txn.js';
import type { WatchEvent as PbWatchEvent } from './gen/mascc/v1/watch.js';
import type {
  AbortResult, AdaptItem, CheckRun, Envelope, Finding, LandOutcome, LandResult, Lease, Lines, Observation, PeerVersion,
  PrepareResult, ServerStatus, SyncResult, SyncSkipReason, UncommittedRead, Warning, WarningFilter, Warnings, WatchEvent, Workspace,
} from './types.js';

/** The versions of the mascc service this client speaks: 1 is the package `mascc.v1`. */
export const PROTOCOLS = [1];

export type Fields = Record<string, unknown>;

/** What the server said when the connection opened (`Open`), as `Mascc.server` shows it. */
export interface Hello {
  /** "mascc/<version>". */
  server: string;
  /** The server's version (`<major>.<minor>.<patch>`). */
  version?: string;
  /** The store's path (state.db). */
  store: string;
  pid: number;
  /** The store's revision when the connection opened. */
  revision: number;
  [field: string]: unknown;
}

export function toHello(r: pb.OpenResponse): Hello {
  return { server: r.server, version: r.version, store: r.store, pid: r.pid, revision: r.header?.revision ?? 0 };
}

// ---------------------------------------------------------------- errors

/** The type URL of the error detail. */
export const ERROR_TYPE_URL = 'type.googleapis.com/mascc.v1.MasccError';

/**
 * The MasccError in a google.rpc.Status (the `grpc-status-details-bin` trailer; proto/google/rpc/status.proto), the
 * first of its details whose type is ERROR_TYPE_URL. Null when there is none, or the bytes are not a Status.
 */
export function errorDetail(bytes: Uint8Array): PbError | null {
  try {
    const any = RpcStatus.decode(bytes).details.find((d) => d.typeUrl === ERROR_TYPE_URL);
    return any ? PbError.decode(any.value) : null;
  } catch {
    return null; // not a Status: no detail
  }
}

/** The SDK error of an error detail. `conflict` has `target`, `targetTip` (null: no such branch) and `revision`. */
export function fromError(e: PbError): MasccError {
  const data: Fields = {};
  if (e.revision !== undefined) data.revision = e.revision;
  if (e.target !== undefined) data.target = e.target;
  if (e.targetTip !== undefined) data.targetTip = e.targetTip;
  else if (e.code === 'conflict') data.targetTip = null;
  if (e.compactRevision !== undefined) data.compactRevision = e.compactRevision;
  const message = e.message || 'mascc serve failed';
  return e.code === 'policy' ? new PolicyError(message, data) : new MasccError(e.code || 'internal', message, data);
}

/** The MasccError of a failed call, or null when the status has no detail (it came from the transport). */
export function callError(err: ServiceError | { metadata?: Metadata }): MasccError | null {
  const md = err.metadata;
  if (!md) return null;
  for (const v of md.get('grpc-status-details-bin')) {
    const d = errorDetail(typeof v === 'string' ? Buffer.from(v, 'base64') : v);
    if (d) return fromError(d);
  }
  return null;
}

// ---------------------------------------------------------------- small parts

const nul = <T>(v: T | undefined): T | null => (v === undefined ? null : v);

function linesTo(l: Lines | null | undefined): txn.LineRange | undefined {
  return l ? { start: l[0], end: l[1] } : undefined;
}

function linesFrom(l: txn.LineRange | undefined): Lines | null {
  return l ? [l.start, l.end] : null;
}

/** Set `o[k] = v` when v is defined (the fields Rust skips when None). */
function opt(o: Fields, k: string, v: unknown): void {
  if (v !== undefined) o[k] = v;
}

/** A warning's `envelope.who`: `host` and `work` only when set (as the Rust SDK's JSON). */
function envelopeWho(w: txn.EnvelopeWho | undefined): Envelope['who'] {
  const who: Envelope['who'] = { agent: nul(w?.agent), user: nul(w?.user), workspace: nul(w?.workspace), branch: nul(w?.branch) };
  if (w?.host !== undefined) who.host = w.host;
  if (w?.work !== undefined) who.work = w.work;
  return who;
}

/** Set `o[k] = v` when the list is not empty (an optional list: an empty repeated field means none). */
function optList(o: Fields, k: string, v: unknown[]): void {
  if (v.length) o[k] = v;
}

// ---------------------------------------------------------------- handles and observations

/** The handle of a transaction: it names the transaction by its fields (its workspace's id among them), on any connection. */
export interface Handle {
  workspaceId: string;
  session: string;
  agent: string | null;
  task: string | null;
}

export function toHandle(h: Handle, id: number | null): txn.TxnHandle {
  const t: txn.TxnHandle = { workspaceId: h.workspaceId, session: h.session };
  if (id !== null) t.id = id;
  if (h.agent !== null) t.agent = h.agent;
  if (h.task !== null) t.task = h.task;
  return t;
}

export function fromHandle(t: txn.TxnHandle): { handle: Handle; id: number | null } {
  return { handle: { workspaceId: t.workspaceId, session: t.session, agent: nul(t.agent), task: nul(t.task) }, id: nul(t.id) };
}

/** A workspace as the SDK shows it. */
export function fromWorkspace(w: txn.Workspace): Workspace {
  return { id: w.id, repository: w.repository, kind: w.kind, machine: w.machine, locator: w.locator };
}

/** An observation as the message; an unknown kind fails with code `invalid`, as the server would. */
export function toObservation(o: Observation): txn.Observation {
  switch (o.kind) {
    case 'read':
      return { read: { path: o.path, lines: linesTo(o.lines), content: o.content, versionBefore: o.versionBefore } };
    case 'write':
      return {
        write: {
          path: o.path,
          before: o.before ?? undefined,
          created: o.before === null,
          after: o.after ?? undefined,
          deleted: o.after === null,
          lines: linesTo(o.lines),
          oldLines: linesTo(o.oldLines),
          versionBefore: o.versionBefore,
          versionAfter: o.versionAfter,
          tool: o.tool ? { name: o.tool.name, input: o.tool.input } : undefined,
        },
      };
    case 'search':
      return { search: { pattern: o.pattern, matches: o.matches, path: o.path, glob: o.glob ?? false } };
    default:
      throw new MasccError('invalid', `an observation of an unknown kind: ${JSON.stringify((o as { kind?: unknown }).kind)}`);
  }
}

// ---------------------------------------------------------------- warnings and leases

function fromWarning(w: txn.Warning): Warning {
  const out: Fields = {
    kind: w.kind,
    severity: w.severity,
    path: nul(w.path),
  };
  opt(out, 'symbol', w.symbol);
  opt(out, 'facet', w.facet);
  out.from = { agent: nul(w.source?.agent), workspace: nul(w.source?.workspace) };
  out.text = w.text;
  out.relevant = w.relevant;
  out.createdAt = w.createdAt;
  if (w.read) {
    const r = w.read;
    const read: Fields = { path: r.path, symbol: nul(r.symbol), via: r.via, lines: linesFrom(r.lines) };
    opt(read, 'usePath', r.usePath);
    read.versionRead = nul(r.versionRead);
    read.versionNow = nul(r.versionNow);
    out.read = read;
  }
  opt(out, 'asOf', w.asOf);
  if (w.envelope) {
    const e = w.envelope;
    out.envelope = {
      who: envelopeWho(e.who),
      why: { task: nul(e.why?.task), commitMessage: nul(e.why?.commitMessage) },
      state: nul(e.state),
      active: nul(e.active),
      whyYou: e.whyYou.map((t) => ({ path: t.path, lines: linesFrom(t.lines), how: t.how, word: nul(t.word) })),
      order: e.order ? { change: nul(e.order.change), read: nul(e.order.read), write: nul(e.order.write), relation: e.order.relation } : null,
      merged: nul(e.merged),
      blocksLanding: nul(e.blocksLanding),
      todo: nul(e.todo),
      notOn: nul(e.notOn),
    };
  }
  out.hunks = w.hunks.map((h) => ({ path: h.path, header: h.header, lines: [...h.lines] }));
  out.moreHunks = w.moreHunks;
  out.delivery = w.delivery;
  return out as unknown as Warning;
}

/** A filter as the wire spells it (undefined when it has nothing). */
export function filterTo(f: WarningFilter | undefined): pb.WarningFilter | undefined {
  if (!f || !(f.paths?.length || f.names?.length || f.kinds?.length)) return undefined;
  return { paths: f.paths ?? [], names: f.names ?? [], kinds: f.kinds ?? [] };
}

/** The warnings as an array with `more`, and `asOf` (not enumerable). */
export function fromInvalidations(r: pb.InvalidationsResponse): Warnings {
  const ws = r.warnings.map(fromWarning) as Warnings;
  ws.more = r.more;
  if (r.held !== undefined) Object.defineProperty(ws, 'held', { value: r.held, enumerable: false, writable: true, configurable: true });
  if (r.asOf !== undefined) Object.defineProperty(ws, 'asOf', { value: r.asOf, enumerable: false, writable: true, configurable: true });
  if (r.noCommands) Object.defineProperty(ws, 'noCommands', { value: true, enumerable: false, writable: true, configurable: true });
  return ws;
}

const LEASE_STATES: Record<number, Lease['state']> = {
  [txn.LeaseState.LEASE_STATE_ACTIVE]: 'active',
  [txn.LeaseState.LEASE_STATE_EXPIRED]: 'expired',
  [txn.LeaseState.LEASE_STATE_NONE]: 'none',
};

export function fromLease(l: txn.TxnLease): Lease {
  return { state: LEASE_STATES[l.state] ?? 'none', expiresAt: nul(l.expiresAt), renewedAt: nul(l.renewedAt) };
}

// ---------------------------------------------------------------- uncommitted reads

function fromPeer(p: txn.PeerVersion): PeerVersion {
  const w = p.work;
  const out: Fields = {
    work: { txnId: nul(w?.txnId), workspace: w?.workspace ?? '', branch: nul(w?.branch), who: w?.who ?? '' },
    green: p.green ? { at: p.green.at, command: nul(p.green.command), afterLastChange: p.green.afterLastChange } : null,
    path: p.path,
    symbol: nul(p.symbol),
  };
  opt(out, 'renamedFrom', p.renamedFrom);
  Object.assign(out, {
    state: nul(p.state),
    changedAt: nul(p.changedAt),
    text: nul(p.text),
    lines: linesFrom(p.lines),
    fileText: nul(p.fileText),
    version: nul(p.version),
  });
  return out as unknown as PeerVersion;
}

export function fromRead(r: pb.ReadResponse): UncommittedRead {
  return { target: r.target, kind: r.kind as UncommittedRead['kind'], path: nul(r.path), peers: r.peers.map(fromPeer), text: r.text };
}

// ---------------------------------------------------------------- sync

const SKIP_REASONS: Record<number, SyncSkipReason> = {
  [txn.SyncSkipReason.SYNC_SKIP_REASON_NOT_CLEAN]: 'not_clean',
  [txn.SyncSkipReason.SYNC_SKIP_REASON_IN_PROGRESS_OP]: 'in_progress_op',
  [txn.SyncSkipReason.SYNC_SKIP_REASON_BUDGET]: 'budget',
  [txn.SyncSkipReason.SYNC_SKIP_REASON_POLICY]: 'policy',
  [txn.SyncSkipReason.SYNC_SKIP_REASON_NO_CHANGE]: 'no_change',
  [txn.SyncSkipReason.SYNC_SKIP_REASON_NOT_RELEVANT]: 'not_relevant',
  [txn.SyncSkipReason.SYNC_SKIP_REASON_FAILED]: 'failed',
};

function fromAdapt(a: txn.AdaptItem): AdaptItem {
  const out: Fields = {
    symbol: a.symbol,
    path: a.path,
    change: a.change,
    now: a.now ? { sig: a.now.sig, returns: nul(a.now.returns) } : null,
    sites: a.sites.map((s) => ({ at: s.at, old: nul(s.old) })),
  };
  optList(out, 'callers', a.callers.map((c) => ({ path: c.path, line: c.line, text: c.text })));
  return out as unknown as AdaptItem;
}

/** Null: the message names no result (a server newer than this client). */
export function fromSync(s: txn.SyncResult | undefined): SyncResult | null {
  if (s?.merged) {
    const m = s.merged;
    return {
      result: 'merged',
      target: m.target,
      from: m.from,
      head: m.head,
      tip: m.tip,
      fastForward: m.fastForward,
      files: m.files,
      landed: m.landed.map((l) => ({ txnId: l.txnId, agent: l.agent, files: l.files })),
      adapt: m.adapt.map(fromAdapt),
      text: m.text,
      ms: m.ms,
    };
  }
  if (s?.skipped) {
    const k = s.skipped;
    return { result: 'skipped', reason: SKIP_REASONS[k.reason] ?? 'failed', target: nul(k.target), files: k.files, detail: k.detail, text: nul(k.text), ms: k.ms };
  }
  return null;
}

// ---------------------------------------------------------------- findings and landings

export function fromFinding(f: txn.Finding): Finding {
  let other: Fields | null = null;
  if (f.other) {
    other = {};
    optList(other, 'commits', f.other.commits);
    opt(other, 'txnId', f.other.txnId);
    opt(other, 'sessionId', f.other.sessionId);
    opt(other, 'workspace', f.other.workspace);
  }
  const out: Fields = {
    kind: f.kind,
    severity: f.severity,
    txnId: f.txnId,
    path: nul(f.path),
    lines: linesFrom(f.lines),
    otherLines: linesFrom(f.otherLines),
    precision: f.precision,
    live: f.live,
    other,
    message: f.message,
  };
  optList(out, 'symbols', f.symbols);
  opt(out, 'defPath', f.defPath);
  optList(out, 'callers', f.callers.map((c) => ({ path: c.path, line: c.line, text: c.text })));
  opt(out, 'direction', f.direction);
  opt(out, 'violation', f.violation);
  opt(out, 'level', f.level);
  optList(out, 'diff', f.diff);
  return out as unknown as Finding;
}

function fromCheck(c: txn.CheckRun): CheckRun {
  const out: Fields = { command: c.command, source: c.source, ok: c.ok, code: nul(c.code), ms: c.ms };
  if (c.timedOut) out.timedOut = true;
  out.output = c.output;
  return out as unknown as CheckRun;
}

const OUTCOMES: Record<number, LandOutcome> = {
  [txn.LandOutcome.LAND_OUTCOME_LANDED]: 'landed',
  [txn.LandOutcome.LAND_OUTCOME_REJECTED]: 'rejected',
  [txn.LandOutcome.LAND_OUTCOME_WOULD_LAND]: 'would-land',
  [txn.LandOutcome.LAND_OUTCOME_DEFERRED]: 'deferred',
  [txn.LandOutcome.LAND_OUTCOME_PARTIAL]: 'partial',
};

export function fromLand(r: txn.LandResult): LandResult {
  const out: Fields = {
    txnId: r.txnId,
    branch: nul(r.branch),
    target: r.target,
    result: OUTCOMES[r.result] ?? 'rejected',
    reason: nul(r.reason),
    summary: r.summary,
    blocking: r.blocking.map(fromFinding),
    belowThreshold: r.belowThreshold,
    checks: r.checks.map(fromCheck),
    attempts: r.attempts,
    targetTip: nul(r.targetTip),
    candidate: nul(r.candidate),
    notified: r.notified,
    resolved: r.resolved,
    waitsFor: r.waitsFor,
    reserved: r.reserved,
    landedCheckpoints: r.landedCheckpoints,
    held: r.held.map((h) => ({ commit: h.commit, subject: h.subject, why: h.why })),
    validatedAt: r.validatedAt,
  };
  if (r.readVersion) out.readVersion = { linesChecked: r.readVersion.linesChecked, uses: r.readVersion.uses };
  opt(out, 'adopted', r.adopted);
  if (r.foreignBase) {
    const f = r.foreignBase;
    out.foreignBase = { base: f.base, commits: f.commits.map((c) => ({ sha: c.sha, subject: c.subject })), from: nul(f.from) };
  }
  if (r.prepared) out.prepared = { base: nul(r.prepared.base), moved: r.prepared.moved };
  if (r.readsRecorded === false) out.readsRecorded = false;
  if (r.alreadyLanded) out.alreadyLanded = { by: r.alreadyLanded.by, at: nul(r.alreadyLanded.at), commit: nul(r.alreadyLanded.commit) };
  return out as unknown as LandResult;
}

/** `prepare()`'s result: the wire's fields, and `revision` (the header's). */
export function fromPrepare(r: pb.PrepareResponse): PrepareResult {
  return {
    txnId: r.txnId,
    prepared: r.prepared,
    target: r.target,
    summary: r.summary,
    base: nul(r.base),
    blocking: r.blocking.map(fromFinding),
    findings: r.findings.map(fromFinding),
    revision: r.header?.revision ?? 0,
    ...(r.readsRecorded === false ? { readsRecorded: false as const } : {}),
  };
}

export function fromAbort(r: pb.AbortResponse): AbortResult {
  return { txnId: r.txnId, released: r.released, readersWarned: r.readersWarned };
}

export function fromStatus(r: pb.StatusResponse): ServerStatus {
  return {
    server: r.server,
    version: r.version,
    pid: r.pid,
    store: r.store,
    connections: r.connections,
    hooks: r.hooks,
    watches: r.watches,
    events: r.events,
    compactRevision: r.compactRevision,
    leases: r.leases.map((l) => ({ lease: l.lease, session: l.session, ttl: l.ttl, left: l.left })),
    grpcCalls: r.grpcCalls,
    grpcConnections: r.grpcConnections,
    revision: r.header?.revision ?? 0,
  };
}

// ---------------------------------------------------------------- watch events

/** A watch event in this SDK's flat shape: the fields of its kind beside `event` and `revision`. */
export function fromEvent(watch: string, e: PbWatchEvent): WatchEvent {
  const out: Fields = { watch, revision: e.revision, event: e.event };
  opt(out, 'txn', e.txn);
  opt(out, 'ts', e.ts);
  opt(out, 'detail', e.detail);
  if (e.invalidate) {
    const i = e.invalidate;
    // The transaction whose change it is about is `source.txn` (the body's `sourceTxn`).
    Object.assign(out, { session: i.session, notification: i.notification, kind: i.kind, severity: i.severity, path: nul(i.path), message: i.message, source: { txn: nul(i.sourceTxn) } });
  } else if (e.land) {
    Object.assign(out, { target: nul(e.land.target), commit: nul(e.land.commit) });
  } else if (e.sync) {
    out.skipped = e.sync.skipped;
  } else if (e.lease) {
    out.lease = e.lease.lease;
    out.session = nul(e.lease.session);
  }
  return out as WatchEvent;
}
