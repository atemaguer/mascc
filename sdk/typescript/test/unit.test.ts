// Tests without mascc: the text format, the conversions and the error detail, and the connection rules against a fake
// gRPC server built on the generated service definition (what is retried after a lost connection and what is not,
// handles that need no new Begin, the options checked at Open and sent with every call, where a watch starts and
// starts again, the exit codes of `mascc serve`). Nothing here runs the mascc program.

import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { after, test } from 'node:test';
import { fileURLToPath } from 'node:url';
import * as grpc from '@grpc/grpc-js';
import { Endpoint, OPTIONS_METADATA } from '../src/address.js';
import { Client } from '../src/client.js';
import { MasccError, PolicyError } from '../src/errors.js';
import { Status as RpcStatus } from '../src/gen/google/rpc/status.js';
import { MasccError as PbError } from '../src/gen/mascc/v1/error.js';
import { Event as PbEvent, type EventsRequest, type EventsResponse } from '../src/gen/mascc/v1/events.js';
import * as pb from '../src/gen/mascc/v1/mascc.js';
import { LandOutcome, LandResult as PbLandResult, LeaseState, SyncSkipReason } from '../src/gen/mascc/v1/txn.js';
import { formatWarnings, isWorkspaceId, Mascc, open, type Warning, type Workspace } from '../src/index.js';
import { callError, errorDetail, ERROR_TYPE_URL, fromInvalidations, fromLand, fromLease, fromSync, toObservation } from '../src/wire.js';
import { spawnSync } from 'node:child_process';
import { assertNoRepositoryAround, gitWithin, mkdirWithin, within } from './guard.js';

const tmp = fs.realpathSync(fs.mkdtempSync(path.join('/tmp', 'mascc-ts-unit-')));
assertNoRepositoryAround(tmp);
/** Make `dir` (and its parents), which must be inside tmp. */
const mkdir = (dir: string): string => mkdirWithin(tmp, dir);
/** Every fake server, stopped at the end (some are started by others' handlers). */
const servers: grpc.Server[] = [];
after(() => {
  servers.forEach((s) => s.forceShutdown());
  fs.rmSync(tmp, { recursive: true, force: true });
});

function warning(kind: string, severity: string, text: string): Warning {
  return { kind, severity, text, path: 'a.py', from: { agent: null, workspace: null }, relevant: true, createdAt: 1, hunks: [], moreHunks: 0, delivery: 'interrupt' };
}

test('format: the hooks text block, finding ids at the end of the first line, and how many are left', () => {
  assert.equal(formatWarnings([]), '');
  const ws = Object.assign([warning('stale_read', 'high', 'line one\n  more'), warning('landing', 'info', 'landed')], { more: 2 });
  assert.equal(
    formatWarnings(ws),
    '[mascc] 2 warnings about parallel work in this repository:\n' +
      '- [high] line one [stale_read]\n  more\n' +
      '- [info] landed\n' +
      '- …and 2 more (run `mascc check --live` in this workspace to see all).',
  );
});

/** A google.rpc.Status with these details, as the server puts it in `grpc-status-details-bin`. */
function statusBytes(code: number, message: string, details: Array<{ url: string; value: Uint8Array }>): Buffer {
  return Buffer.from(RpcStatus.encode({ code, message, details: details.map((d) => ({ typeUrl: d.url, value: Buffer.from(d.value) })) }).finish());
}

function detailOf(e: Partial<PbError> & { code: string }): Buffer {
  return statusBytes(9, e.message ?? '', [{ url: 'type.googleapis.com/other.Thing', value: new Uint8Array([1, 2]) }, { url: ERROR_TYPE_URL, value: PbError.encode(PbError.fromPartial(e)).finish() }]);
}

test('errors: the MasccError of the status details; codes kept as strings; conflict with its values; policy is a PolicyError', () => {
  const md = new grpc.Metadata();
  md.set('grpc-status-details-bin', detailOf({ code: 'conflict', message: 'main moved', target: 'main', targetTip: 'abc', revision: 7 }));
  const c = callError({ metadata: md });
  assert.ok(c instanceof MasccError);
  assert.equal(c.code, 'conflict');
  assert.equal(c.message, 'main moved');
  assert.equal(c.targetTip, 'abc');
  assert.equal(c.revision, 7);
  assert.equal(c.target, 'main');
  assert.deepEqual(c.data, { revision: 7, target: 'main', targetTip: 'abc' });
  // A conflict on a target that does not exist: targetTip null.
  assert.equal(errorDetail(detailOf({ code: 'conflict', message: 'x', target: 'gone', revision: 1 })) !== null, true);
  const gone = new grpc.Metadata();
  gone.set('grpc-status-details-bin', detailOf({ code: 'conflict', message: 'x', target: 'gone', revision: 1 }));
  assert.equal(callError({ metadata: gone })!.targetTip, null);
  const p = new grpc.Metadata();
  p.set('grpc-status-details-bin', detailOf({ code: 'policy', message: '<sdk policy>: warn.enabled: expected a boolean', revision: 3 }));
  const pe = callError({ metadata: p });
  assert.ok(pe instanceof PolicyError && pe instanceof MasccError);
  assert.equal(pe.code, 'policy');
  const f = new grpc.Metadata();
  f.set('grpc-status-details-bin', detailOf({ code: 'from-the-future', message: 'x', compactRevision: 4 }));
  assert.equal(callError({ metadata: f })!.code, 'from-the-future');
  assert.equal(callError({ metadata: f })!.compactRevision, 4);
  // No detail (the transport's): null.
  assert.equal(callError({ metadata: new grpc.Metadata() }), null);
  assert.equal(errorDetail(new Uint8Array([0xff, 0xff])), null);
});

test('conversions: the old JSON shapes (line ranges, unions, enums, null for absent)', () => {
  assert.deepEqual(toObservation({ kind: 'read', path: 'a.py', lines: [2, 4] }), { read: { path: 'a.py', lines: { start: 2, end: 4 }, content: undefined, versionBefore: undefined } });
  const w = toObservation({ kind: 'write', path: 'a.py', before: null, after: 'x' }).write!;
  assert.equal(w.created, true);
  assert.equal(w.deleted, false);
  assert.equal(w.before, undefined);
  assert.equal(toObservation({ kind: 'write', path: 'a.py', before: 'x', after: null }).write!.deleted, true);
  assert.throws(() => toObservation({ kind: 'nope' } as never), (e: MasccError) => e.code === 'invalid');
  assert.deepEqual(fromSync({ skipped: { reason: SyncSkipReason.SYNC_SKIP_REASON_NOT_CLEAN, files: [], detail: 'd', ms: 3 } }), {
    result: 'skipped', reason: 'not_clean', target: null, files: [], detail: 'd', text: null, ms: 3,
  });
  assert.equal(fromSync({}), null);
  assert.deepEqual(fromLease({ state: LeaseState.LEASE_STATE_EXPIRED, expiresAt: 5 }), { state: 'expired', expiresAt: 5, renewedAt: null });
  const land = fromLand(pb.CommitResponse.fromPartial({ result: { txnId: 3, target: 'main', result: LandOutcome.LAND_OUTCOME_WOULD_LAND, attempts: 1, blocking: [{ kind: 'ww', severity: 'high', txnId: 3, lines: { start: 1, end: 2 }, precision: 'lines', message: 'm' }] } }).result!);
  assert.equal(land.result, 'would-land');
  assert.equal(land.branch, null);
  assert.equal(land.targetTip, null);
  assert.ok(!('readVersion' in land) && !('prepared' in land) && !('adopted' in land));
  const f = land.blocking[0]!;
  assert.deepEqual(f.lines, [1, 2]);
  assert.equal(f.otherLines, null);
  assert.equal(f.path, null);
  assert.equal(f.other, null);
  assert.ok(!('symbols' in f) && !('callers' in f) && !('diff' in f), 'empty optional lists are left out');
  // A warning's envelope: `who.host` and `who.work` (the other work's host and global id) only when the server set them.
  const envelope = (who: { agent: string; host?: string; work?: string }) =>
    fromInvalidations(pb.InvalidationsResponse.fromPartial({ warnings: [{ kind: 'ww', severity: 'high', text: 't', envelope: { who } }] }))[0]!.envelope!.who;
  assert.deepEqual(envelope({ agent: 'alice', host: 'ha', work: 'ha:7' }), { agent: 'alice', user: null, workspace: null, branch: null, host: 'ha', work: 'ha:7' });
  assert.deepEqual(envelope({ agent: 'alice' }), { agent: 'alice', user: null, workspace: null, branch: null });
});

// ---------------------------------------------------------------- a fake server

type Handlers = Partial<Record<string, grpc.handleUnaryCall<unknown, unknown> | grpc.handleServerStreamingCall<unknown, unknown>>>;

/** A gRPC server of the generated service at `sock`; a call without a handler fails with UNIMPLEMENTED. */
async function fakeServer(sock: string, h: Handlers, calls: string[] = []): Promise<grpc.Server> {
  const s = new grpc.Server();
  servers.push(s);
  const impl: Record<string, unknown> = {};
  for (const name of Object.keys(pb.MasccService)) {
    impl[name] = (call: { metadata: grpc.Metadata }, cb?: grpc.sendUnaryData<unknown>) => {
      serverOf.set(call, s);
      calls.push(name);
      const f = h[name] ?? (name === 'open' ? (_c: unknown, done: grpc.sendUnaryData<unknown>) => done(null, opened()) : undefined);
      if (f) return (f as (c: unknown, d?: unknown) => void)(call, cb);
      if (cb) cb({ code: grpc.status.UNIMPLEMENTED, details: name });
      else (call as unknown as grpc.ServerWritableStream<unknown, unknown>).destroy(Object.assign(new Error(name), { code: grpc.status.UNIMPLEMENTED }));
    };
  }
  s.addService(pb.MasccService, impl as grpc.UntypedServiceImplementation);
  mkdir(path.dirname(sock));
  fs.rmSync(sock, { force: true });
  // A server stopped before its bind completed (under Bun it answers calls before: see serverOf) is no failure.
  await new Promise<void>((resolve, reject) => s.bindAsync(`unix:${sock}`, grpc.ServerCredentials.createInsecure(), (e) => (e && !stopped.has(s) ? reject(e) : resolve())));
  return s;
}

function opened(pid = 1): pb.OpenResponse {
  return { header: { revision: 1 }, server: 'mascc/fake', version: '0.0.0', store: 'x', pid, user: 'me' };
}

/** Fail a unary call with a mascc error in the details. */
function fail(cb: grpc.sendUnaryData<unknown>, code: number, e: Partial<PbError> & { code: string }): void {
  const md = new grpc.Metadata();
  md.set('grpc-status-details-bin', detailOf(e));
  cb({ code, details: e.message ?? e.code, metadata: md });
}

/** The workspace id the fake servers answer with. */
const WS = 'ws-00000000000000aa';

const OPTIONS: pb.ConnectionOptions = { repo: '/r', policy: { warn: { enabled: false } }, policyFiles: false, client: 'test' };

function client(dir: string, o: Partial<{ autoStart: boolean; bin: string; options: pb.ConnectionOptions }> = {}): Client {
  const options = o.options ?? OPTIONS;
  return new Client({
    repo: dir, bin: o.bin ?? 'mascc-not-used', env: process.env, autoStart: o.autoStart ?? false, startTimeoutMs: 3000,
    endpoint: new Endpoint({ kind: 'unix', path: path.join(dir, 'grpc.sock') }, options), options, stateDir: dir,
  });
}

const stopped = new WeakSet<grpc.Server>();
function stop(s: grpc.Server): void {
  stopped.add(s);
  s.forceShutdown();
}

/**
 * The server a call came to. A handler that stops its own server uses this, not a variable set when fakeServer
 * resolves: under Bun the server answers before its bindAsync callback runs, so such a variable may still name the
 * server before it.
 */
const serverOf = new WeakMap<object, grpc.Server>();
function stopOwn(call: unknown): void {
  stop(serverOf.get(call as object)!);
}

test('Open carries the options and checks them; every call carries them as mascc-options-bin; open makes no other call', async () => {
  const dir = path.join(tmp, 'options');
  const seen: Array<pb.ConnectionOptions | undefined> = [];
  const calls: string[] = [];
  const srv = await fakeServer(path.join(dir, 'grpc.sock'), {
    open: (call, cb) => {
      seen.push((call.request as pb.OpenRequest).options);
      cb(null, opened());
    },
    revision: (call, cb) => {
      const v = call.metadata.get(OPTIONS_METADATA)[0] as Buffer;
      seen.push(pb.ConnectionOptions.decode(v));
      cb(null, { header: { revision: 9 } });
    },
  }, calls);
  const c = client(dir);
  const m = new Mascc(c, null);
  await c.connection();
  assert.deepEqual(calls, ['open'], 'nothing but Open when the connection opens (no Begin to check the policy)');
  assert.equal(await m.revision(), 9);
  assert.deepEqual(seen, [OPTIONS, OPTIONS]);
  await m.close();
  stop(srv);

  // An invalid policy fails at Open, with code policy.
  const dir2 = path.join(tmp, 'options-bad');
  const srv2 = await fakeServer(path.join(dir2, 'grpc.sock'), { open: (_c, cb) => fail(cb, grpc.status.INVALID_ARGUMENT, { code: 'policy', message: '<sdk policy>: warn.enabled: expected a boolean' }) });
  const c2 = client(dir2);
  await assert.rejects(c2.connection(), (e) => e instanceof PolicyError && /warn.enabled/.test(e.message));
  c2.close();
  stop(srv2);
});

test('a lost connection: a write in flight fails with `connection`; a read is sent once more on a new connection, only once', async () => {
  const dir = path.join(tmp, 'lost');
  const sock = path.join(dir, 'grpc.sock');
  const calls: string[] = [];
  let srv = await fakeServer(sock, { abort: () => stop(srv) }, calls);
  const c = client(dir);
  await assert.rejects(c.call('abort', { txn: { workspaceId: 'ws-0000000000000001', session: 's' }, redo: false }), (e: MasccError) => e.code === 'connection' && e.data.lost === true && /not sent again/.test(e.message));
  assert.deepEqual(calls.filter((x) => x !== 'open'), ['abort']);

  // A commit is sent once more (spec/sdk.md "Landing work twice": a landing asked for again answers the one done).
  calls.length = 0;
  let next: Promise<grpc.Server> | null = null;
  const commitReq = { txn: { workspaceId: 'ws-0000000000000001', session: 's' }, force: false, dryRun: false, accept: [], noDefer: false, expect: undefined };
  srv = await fakeServer(sock, {
    commit: (c: unknown) => {
      stopOwn(c);
      next = fakeServer(sock, { commit: (_c, cb) => cb(null, { header: { revision: 3 }, result: PbLandResult.fromPartial({ txnId: 1, target: 'main', result: LandOutcome.LAND_OUTCOME_LANDED, summary: 'The changes were already in main: commit() landed them.', alreadyLanded: { by: 'commit()', at: 5, commit: 'c0ffee' } }) }) }, calls);
    },
  }, calls);
  const landed = await c.call('commit', commitReq);
  assert.equal(landed.result?.alreadyLanded?.by, 'commit()');
  assert.deepEqual(calls.filter((x) => x !== 'open'), ['commit', 'commit']);
  stop(await next!);
  // Lost twice: `connection`, which says how to find out.
  const dropCommits = (): Handlers => ({ commit: (c: unknown) => { stopOwn(c); cur2 = fakeServer(sock, dropCommits()); } });
  let cur2 = fakeServer(sock, dropCommits());
  await cur2;
  await assert.rejects(c.call('commit', commitReq), (e: MasccError) => e.code === 'connection' && e.data.lost === true && /after it was sent again/.test(e.message) && /alreadyLanded/.test(e.message));
  stop(await cur2);

  // A read whose connection drops is sent again, on a new connection (a new server at the same socket).
  calls.length = 0;
  let second: Promise<grpc.Server> | null = null;
  srv = await fakeServer(sock, {
    validate: (c: unknown) => {
      stopOwn(c);
      second = fakeServer(sock, { validate: (_c, cb) => cb(null, { header: { revision: 2 }, findings: [] }) }, calls);
    },
  }, calls);
  const r = await c.call('validate', { txn: { workspaceId: 'ws-0000000000000001', session: 's' }, live: false });
  assert.deepEqual(r.findings, []);
  assert.deepEqual(calls.filter((x) => x !== 'open'), ['validate', 'validate']);
  stop(await second!);

  // ... but only once.
  const dropAll = (): Handlers => ({ validate: (c: unknown) => { stopOwn(c); cur = fakeServer(sock, dropAll()); } });
  let cur = fakeServer(sock, dropAll());
  await cur;
  await assert.rejects(c.call('validate', { txn: { workspaceId: 'ws-0000000000000001', session: 's' }, live: false }), (e: MasccError) => e.code === 'connection' && e.data.lost === true);
  c.close();
  stop(await cur);
});

test('a call when the server is gone is never sent: it goes, once, to the next server; no new Begin (handles are valid anywhere)', async () => {
  const dir = path.join(tmp, 'handles');
  const sock = path.join(dir, 'grpc.sock');
  const calls: string[] = [];
  const handles: unknown[] = [];
  const h: Handlers = {
    begin: (call, cb) => {
      const r = call.request as pb.BeginRequest;
      cb(null, { header: { revision: 1 }, txn: { workspaceId: r.workspaceId ?? WS, session: r.session ?? 'sx', agent: r.agent } });
    },
    observe: (call, cb) => {
      handles.push((call.request as pb.ObserveRequest).txn);
      cb(null, { header: { revision: 2 }, txnId: 7 });
    },
  };
  let srv = await fakeServer(sock, h, calls);
  const m = new Mascc(client(dir), null);
  await m.client.connection();
  const t = await m.begin({ workspace: '/w', agent: 'alice', session: 's1' });
  assert.equal((await t.observe({ kind: 'read', path: 'a.py' })).txn, 7);
  stop(srv);
  srv = await fakeServer(sock, h, calls);
  // The old connection is gone; the next observe is sent once, on a new connection, with the same handle. (grpc-js
  // may connect to the new server by itself, without a new Open: the options go with every call anyway.)
  assert.equal((await t.observe({ kind: 'read', path: 'a.py' })).txn, 7);
  assert.deepEqual(calls.filter((x) => x !== 'open'), ['begin', 'observe', 'observe']);
  const fields = (x: unknown) => Object.fromEntries(Object.entries(x as object).filter(([, v]) => v !== undefined));
  assert.deepEqual(handles.map(fields), [{ workspaceId: WS, session: 's1', agent: 'alice' }, { id: 7, workspaceId: WS, session: 's1', agent: 'alice' }]);
  await m.close();
  stop(srv);
});

test('begin names the workspace by id (a Workspace or an id) or by a git-worktree locator (any other string, made absolute)', async () => {
  const dir = path.join(tmp, 'where');
  const sock = path.join(dir, 'grpc.sock');
  const begun: pb.BeginRequest[] = [];
  const registered: pb.RegisterWorkspaceRequest[] = [];
  const ws: Workspace = { id: 'ws-0123456789abcdef', repository: 'repo-key', kind: 'git-worktree', machine: 'm1', locator: '/w' };
  const srv = await fakeServer(sock, {
    begin: (call, cb) => {
      const r = call.request as pb.BeginRequest;
      begun.push(r);
      cb(null, { header: { revision: 1 }, txn: { workspaceId: r.workspaceId ?? ws.id, session: 's1' } });
    },
    registerWorkspace: (call, cb) => {
      registered.push(call.request as pb.RegisterWorkspaceRequest);
      cb(null, ws);
    },
    listWorkspaces: (_c, cb) => cb(null, { header: { revision: 1 }, workspaces: [ws, { ...ws, id: 'ws-00000000000000bb', locator: '/v' }] }),
  });
  const m = new Mascc(client(dir), null);
  await m.client.connection();
  const t = await m.begin({ workspace: ws });
  assert.equal(t.workspaceId, ws.id);
  await m.begin({ workspace: ws.id });
  await m.begin({ workspace: '/w/src' });
  await m.begin({ workspace: 'rel/dir' });
  await m.begin({ workspace: 'ws-0123' }); // not an id: a path
  const where = (r: pb.BeginRequest) => (r.workspaceId !== undefined ? { workspaceId: r.workspaceId } : { locate: r.locate });
  assert.deepEqual(begun.map(where), [
    { workspaceId: ws.id },
    { workspaceId: ws.id },
    { locate: { kind: 'git-worktree', locator: '/w/src' } },
    { locate: { kind: 'git-worktree', locator: path.resolve('rel/dir') } },
    { locate: { kind: 'git-worktree', locator: path.resolve('ws-0123') } },
  ]);
  assert.ok(begun.every((r) => r.session === undefined), 'no session: the server makes the default one');
  // register: a git-worktree locator is made absolute; another kind's is sent as it is.
  assert.deepEqual(await m.workspaces.register('git-worktree', 'rel', 'owner-1'), ws);
  await m.workspaces.register('sandbox', 'box-1');
  assert.deepEqual(registered.map((r) => [r.workspace?.kind, r.workspace?.locator, r.owner]), [
    ['git-worktree', path.resolve('rel'), 'owner-1'],
    ['sandbox', 'box-1', undefined],
  ]);
  assert.deepEqual((await m.workspaces.list()).map((w) => [w.id, w.locator]), [[ws.id, '/w'], ['ws-00000000000000bb', '/v']]);
  await m.close();
  await assert.rejects(m.workspaces.list(), (e: MasccError) => e.code === 'closed');
  stop(srv);
});

test('isWorkspaceId: ws- and 16 hexadecimal digits', () => {
  assert.equal(isWorkspaceId('ws-0123456789abcdef'), true);
  assert.equal(isWorkspaceId('ws-0123456789ABCDEF'), true);
  for (const s of ['ws-0123456789abcde', 'ws-0123456789abcdef0', 'ws-0123456789abcdeg', 'wt-0123456789abcdef', '/ws-0123456789abcdef', '']) {
    assert.equal(isWorkspaceId(s), false, s);
  }
});

test('watch: starts where the server says; after a drop it watches again from the last revision; compacted: from compactRevision, read again', async () => {
  const dir = path.join(tmp, 'watch');
  const sock = path.join(dir, 'grpc.sock');
  const froms: Array<number | undefined> = [];
  let invalidations = 0;
  let streams: grpc.ServerWritableStream<pb.WatchRequest, pb.WatchResponse>[] = [];
  const h = (compactBelow: number): Handlers => ({
    begin: (_c, cb) => cb(null, { header: { revision: 1 }, txn: { workspaceId: WS, session: 's1' } }),
    invalidations: (_c, cb) => {
      invalidations++;
      cb(null, { header: { revision: 1 }, warnings: [], more: 0 });
    },
    watch: (call: unknown) => {
      const s = call as grpc.ServerWritableStream<pb.WatchRequest, pb.WatchResponse>;
      const from = s.request.fromRevision;
      froms.push(from);
      if (from !== undefined && from < compactBelow) {
        const md = new grpc.Metadata();
        md.set('grpc-status-details-bin', detailOf({ code: 'compacted', message: 'gone', compactRevision: compactBelow }));
        s.emit('error', { code: grpc.status.OUT_OF_RANGE, details: 'compacted', metadata: md });
        return;
      }
      streams.push(s);
      s.write({ header: { revision: 40 }, created: { watchId: 'w1', fromRevision: from ?? 40, fromCurrent: from === undefined } });
      s.write({ header: { revision: 41 }, event: { revision: 41, event: 'invalidate', txn: undefined, detail: undefined, invalidate: { session: 's1', notification: 1, kind: 'stale_read', severity: 'high', message: 'x' } } });
    },
  });
  let srv = await fakeServer(sock, h(0));
  const m = new Mascc(client(dir), null);
  await m.client.connection();
  await m.begin({ workspace: '/w' });
  m.on('invalidate', () => {});
  // The first watch has no `from`; created says 40; the event at 41 makes it fetch.
  const until = async (f: () => boolean) => {
    for (let i = 0; i < 250 && !f(); i++) await new Promise((r) => setTimeout(r, 20));
    assert.ok(f());
  };
  await until(() => invalidations >= 2);
  assert.deepEqual(froms, [undefined]);
  // The connection drops: it watches again from 41 (the last event), with no new read of the state.
  const before = invalidations;
  streams = [];
  stop(srv);
  srv = await fakeServer(sock, h(0));
  await until(() => froms.length === 2);
  assert.equal(froms[1], 41);
  // The next server has compacted below 100: watch from 100 and read every transaction's invalidations again.
  streams = [];
  stop(srv);
  srv = await fakeServer(sock, h(100));
  await until(() => froms.length === 4);
  assert.deepEqual(froms.slice(2), [41, 100]);
  await until(() => invalidations > before + 1);
  await m.close();
  stop(srv);
});

/**
 * What one Events call of the fake does: append revisions first (events written while the client is not connected),
 * then `started` (unless `beforeStarted`), at most `events` events (null: all, and the stream stays open), then a drop.
 */
interface StreamPlan { append: number; beforeStarted?: boolean; events: number | null }

/** A fake server whose Events streams drop as `plans` say, from a store at revision `rev`; `asked`: each call's since. */
async function eventsServer(sock: string, rev: number, plans: StreamPlan[]): Promise<{ asked: Array<number | undefined>; srv: grpc.Server }> {
  const asked: Array<number | undefined> = [];
  const srv = await fakeServer(sock, {
    revision: (_c, cb) => cb(null, { header: { revision: rev } }),
    events: (call: unknown) => {
      const s = call as grpc.ServerWritableStream<EventsRequest, EventsResponse>;
      asked.push(s.request.since);
      const p = plans.shift() ?? { append: 0, events: null };
      rev += p.append;
      const from = s.request.since ?? rev;
      if (!p.beforeStarted) {
        s.write({ revision: from, started: { since: from, fromCurrent: s.request.since === undefined, user: 'me', kinds: [] } });
        for (let r = from + 1, n = 0; r <= rev && (p.events === null || n < p.events); r++, n++) {
          s.write({ revision: r, event: PbEvent.fromPartial({ revision: r, kind: 'begun', ts: r }) });
        }
      }
      if (p.beforeStarted || p.events !== null) setTimeout(() => s.emit('error', { code: grpc.status.UNAVAILABLE, details: 'the connection was lost' }), 20);
    },
  });
  return { asked, srv };
}

/** Each later drop: before `started`, after it with no event, after two events; then live. */
const DROPS: StreamPlan[] = [{ append: 2, beforeStarted: true, events: null }, { append: 1, events: 0 }, { append: 1, events: 2 }, { append: 1, events: null }];

test('events() without since: from the store revision when opened; a drop before the first event, or before started, loses nothing, at every reconnect', { timeout: 15_000 }, async () => {
  const dir = path.join(tmp, 'events-cursor');
  const { asked, srv } = await eventsServer(path.join(dir, 'grpc.sock'), 5, DROPS.map((p) => ({ ...p })));
  const m = new Mascc(client(dir), null);
  const st = m.events();
  assert.equal(await st.origin, 5, 'where it starts: the revision Revision answered');
  const got: number[] = [];
  for await (const e of st) {
    got.push(e.revision);
    if (got.length === 5) break;
  }
  assert.deepEqual(got, [6, 7, 8, 9, 10], 'every event after the open, once, in order');
  assert.deepEqual(asked, [5, 5, 5, 7], 'every subscription names a revision');
  await m.close();
  stop(srv);
});

test("on(kind) without since: the same, through the stream that feeds the listeners", { timeout: 15_000 }, async () => {
  const dir = path.join(tmp, 'on-cursor');
  const { asked, srv } = await eventsServer(path.join(dir, 'grpc.sock'), 5, DROPS.map((p) => ({ ...p })));
  const m = new Mascc(client(dir), null);
  const got: number[] = [];
  m.on('begun', (e) => got.push(e.revision));
  for (let i = 0; i < 250 && got.length < 5; i++) await new Promise((r) => setTimeout(r, 20));
  assert.deepEqual(got, [6, 7, 8, 9, 10]);
  assert.deepEqual(asked, [5, 5, 5, 7]);
  await m.close();
  stop(srv);
});

test('autoStart off: no server answers, a clear `connection` error; after close, `closed`', async () => {
  const dir = path.join(tmp, 'none');
  mkdir(dir);
  const c = client(dir);
  await assert.rejects(c.call('revision', {}), (e: MasccError) => e.code === 'connection' && /autoStart is off/.test(e.message));
  c.close();
  await assert.rejects(c.call('revision', {}), (e: MasccError) => e.code === 'closed');
});

/** A stand-in for the mascc program: `store path --json` names `dir`; `serve` runs `serve` (shell) in it. */
function fakeMascc(dir: string, serve: string, enabled = true): string {
  mkdir(dir);
  const bin = path.join(dir, 'fake-mascc');
  const json = JSON.stringify({ store: `${dir}/state.db`, dir, enabled, socket: `${dir}/grpc.sock`, grpcSocket: `${dir}/grpc.sock` });
  fs.writeFileSync(bin, `#!/bin/sh\ncase "$1" in\n  store) echo '${json}' ;;\n  serve) ${serve} ;;\n  *) exit 9 ;;\nesac\n`, { mode: 0o755 });
  return bin;
}

test('auto-start: mascc serve exit 4 is not-enabled; exit 3 (another server serves) means use that one; exit 1 fails at once', async () => {
  const d4 = path.join(tmp, 'exit4');
  await assert.rejects(open(d4, { mascc: fakeMascc(d4, 'exit 4'), leaseTtl: 0 }), (e: MasccError) => e.code === 'not-enabled');
  const d1 = path.join(tmp, 'exit1');
  await assert.rejects(open(d1, { mascc: fakeMascc(d1, 'exit 1'), leaseTtl: 0 }), (e: MasccError) => e.code === 'connection' && /exited with code 1/.test(e.message));
  // Exit 3: the other server comes up a little later; this client uses it.
  const d3 = path.join(tmp, 'exit3');
  const bin = fakeMascc(d3, 'exit 3');
  let srv: grpc.Server | null = null;
  setTimeout(() => void fakeServer(path.join(d3, 'grpc.sock'), { open: (_c, cb) => cb(null, opened(4242)) }).then((s) => (srv = s)), 300);
  const m = await open(d3, { mascc: bin, leaseTtl: 0 });
  assert.equal(m.server?.pid, 4242);
  await m.close();
  stop(srv!);
  // Not enabled, create false: not-enabled without starting anything.
  const dn = path.join(tmp, 'disabled');
  await assert.rejects(open(dn, { mascc: fakeMascc(dn, 'exit 9', false), create: false }), (e: MasccError) => e.code === 'not-enabled');
});

// A missing mascc program: the error says what was tried and where it came from, in the Python SDK's words. The
// environment is given (an empty PATH), so no real mascc can be found.
const NOT_FOUND = 'the mascc program was not found: tried ';
const INSTALL = '. Install mascc on PATH, or name it with the `mascc` option or MASCC_BIN';

/** The message of the `connection` error that `open` fails with, checking the code. */
async function openError(dir: string, options: Parameters<typeof open>[1]): Promise<string> {
  mkdir(dir);
  mkdir(path.join(dir, 'empty-path'));
  try {
    await open(dir, { leaseTtl: 0, ...options });
  } catch (e) {
    assert.equal((e as MasccError).code, 'connection');
    return (e as Error).message;
  }
  assert.fail('open succeeded without a mascc program');
}

test('mascc not found, the default: tried `mascc` on PATH, no option and MASCC_BIN not set', async () => {
  const dir = path.join(tmp, 'nf-default');
  const env = { PATH: path.join(dir, 'empty-path') };
  const want = `${NOT_FOUND}\`mascc\` on PATH (the default: no \`mascc\` option, MASCC_BIN not set)${INSTALL}`;
  assert.equal(await openError(dir, { env }), want);
  // An empty MASCC_BIN is not set.
  assert.equal(await openError(dir, { env: { ...env, MASCC_BIN: '' } }), want);
});

test('mascc not found, from MASCC_BIN: tried its path', async () => {
  const dir = path.join(tmp, 'nf-env');
  const bin = path.join(dir, 'no-such-mascc');
  const env = { PATH: path.join(dir, 'empty-path'), MASCC_BIN: bin };
  assert.equal(await openError(dir, { env }), `${NOT_FOUND}${bin} (from MASCC_BIN)${INSTALL}`);
  // A name, not a path: looked for on PATH.
  assert.equal(await openError(dir, { env: { ...env, MASCC_BIN: 'no-such-mascc' } }), `${NOT_FOUND}\`no-such-mascc\` on PATH (from MASCC_BIN)${INSTALL}`);
});

test('mascc not found, from the `mascc` option: tried it, even with MASCC_BIN set', async () => {
  const dir = path.join(tmp, 'nf-option');
  const bin = path.join(dir, 'no-such-mascc');
  const env = { PATH: path.join(dir, 'empty-path'), MASCC_BIN: path.join(dir, 'other-mascc') };
  assert.equal(await openError(dir, { mascc: bin, env }), `${NOT_FOUND}${bin} (from the \`mascc\` option)${INSTALL}`);
  assert.equal(await openError(dir, { mascc: 'no-such-mascc', env: { PATH: env.PATH } }), `${NOT_FOUND}\`no-such-mascc\` on PATH (from the \`mascc\` option)${INSTALL}`);
});

test('a socket path longer than a socket address is reached through a short link, removed at close', async () => {
  const dir = path.join(tmp, 'long');
  const srv = await fakeServer(path.join(dir, 'grpc.sock'), {});
  let deep = path.join(tmp, 'deep');
  while (deep.length < 140) deep = path.join(deep, 'a-long-directory-name');
  mkdir(path.dirname(deep));
  fs.symlinkSync(dir, deep);
  assert.ok(Buffer.byteLength(path.join(deep, 'grpc.sock')) > 108);
  const c = client(deep);
  await c.connection();
  assert.equal(c.hello?.server, 'mascc/fake');
  const links = () => fs.readdirSync('/tmp').filter((f) => f.startsWith('mascc-') && fs.existsSync(path.join('/tmp', f, 'd')) && fs.realpathSync(path.join('/tmp', f, 'd')) === fs.realpathSync(deep));
  assert.equal(links().length, 1, 'kept while connected: grpc-js connects again by itself');
  c.close();
  assert.equal(links().length, 0);
  stop(srv);
});

test('nothing here touches a real repository', () => {
  assert.ok(tmp.startsWith('/tmp/') || tmp.startsWith('/private/tmp/'), tmp);
  assert.ok(!fs.existsSync(path.join(os.tmpdir(), 'grpc.sock')));
});

test('format: a warning shows its envelope, its hunks, then what to do; a held line ends the block', () => {
  const w: Warning = {
    ...warning('stale_read', 'high', 'docs/guide.md: bob changed line 5. Your README.md line 5 uses `install`.'),
    envelope: {
      who: { agent: 'bob', user: 'ann', workspace: 'wt-b', branch: 'b' },
      why: { task: 'docs', commitMessage: null },
      state: 'uncommitted',
      active: true,
      whyYou: [{ path: 'README.md', lines: [5, 5], how: 'uses', word: 'install' }],
      order: { change: 9, read: null, write: 7, relation: 'after-write' },
      merged: false,
      blocksLanding: false,
      todo: 'see their change: `mascc diff --uncommitted docs/guide.md`',
      notOn: null,
    },
    hunks: [{ path: 'docs/guide.md', header: '@@ -5,1 +5,1 @@', lines: ['-## Install', '+## Setup'] }],
    moreHunks: 1,
  };
  const ws = Object.assign([w], { more: 0, held: '- 2 more warnings held' });
  assert.equal(
    formatWarnings(ws),
    [
      '[mascc] 1 warning about parallel work in this repository:',
      '- [high] docs/guide.md: bob changed line 5. Your README.md line 5 uses `install`. [stale_read]',
      '  Their work: user ann; task "docs"; uncommitted, still being worked on.',
      '  For you: It may concern you: a name matches, mascc did not check more.',
      '  Their change, docs/guide.md @@ -5,1 +5,1 @@:',
      '    -## Install',
      '    +## Setup',
      '  1 more hunk in this change: `mascc diff --uncommitted docs/guide.md`',
      '- 2 more warnings held',
    ].join('\n'),
  );
  assert.equal(formatWarnings(Object.assign([], { more: 0, held: '- 1 more warning held' })), '[mascc] Warnings about parallel work in this repository:\n- 1 more warning held');
  // automation.lander harness (noCommands): the server gives texts without mascc commands, and format adds none.
  const harness = Object.assign([{ ...w, envelope: { ...w.envelope!, todo: null } }], { more: 3, noCommands: true });
  const text = formatWarnings(harness);
  assert.doesNotMatch(text, /`mascc /, text);
  assert.match(text, /\n {2}1 more hunk in this change\.\n- …and 3 more\.$/, text);
  // Overlapping lines keep the stronger words; not landed, nothing the agent built on changed: the two meet when both
  // land. Stale only once it landed.
  const lines: Warning = { ...w, envelope: { ...w.envelope!, whyYou: [{ path: 'README.md', lines: [5, 5], how: 'wrote', word: null }] } };
  assert.match(formatWarnings([lines]), /\n {2}For you: Your change to README\.md line 5 and theirs will be combined when both land; check they fit together\.\n/);
  // The same lines changed by both (the text says so): they conflict rather than combine.
  const same: Warning = { ...lines, text: 'README.md: bob changed line 5. Whoever integrates second will have to resolve a conflict there; keep your change minimal, or coordinate.' };
  assert.match(formatWarnings([same]), /\n {2}For you: Your change to README\.md line 5 and theirs overlap: they conflict when the second of you lands\.\n/);
  const landed: Warning = { ...lines, envelope: { ...lines.envelope!, state: 'landed', active: null } };
  assert.match(formatWarnings([landed]), /\n {2}For you: It came after your write of README\.md line 5: what you built is stale\./);
  const read: Warning = { ...w, envelope: { ...w.envelope!, whyYou: [{ path: 'README.md', lines: [5, 5], how: 'read', word: null }], order: { change: 9, read: 7, write: null, relation: 'after-read' } } };
  assert.match(formatWarnings([read]), /\n {2}For you: What you read in README\.md line 5 does not have their change: they have not landed it\.\n/);
  // News of another branch: the branch it is on, and the target it is not on (crates/stig/live envelope.rs).
  const branch: Warning = { ...w, envelope: { ...w.envelope!, who: { ...w.envelope!.who, branch: 'feature/alice' }, state: 'committed', active: null, notOn: 'main' } };
  assert.match(formatWarnings([branch]), /\n {2}Their work: user ann; task "docs"; committed on feature\/alice, not on main\./);
});

test('the guard: git and new directories only inside the test\'s own directory, in no repository but its own', () => {
  const base = mkdir(path.join(tmp, 'guard'));
  const here = path.dirname(fileURLToPath(import.meta.url));
  // A clone that was not made: an empty path (git would run in the cwd) or a missing one.
  assert.throws(() => gitWithin(base, ''), /empty path/);
  assert.throws(() => gitWithin(base, path.join(base, 'not-made')), /does not exist/);
  // Outside: this checkout (the test's own files), the root itself.
  assert.throws(() => gitWithin(base, here), /outside/);
  assert.throws(() => within(base, base), /outside/);
  assert.throws(() => mkdirWithin(base, path.join(here, 'x')), /outside/);
  assert.equal(fs.existsSync(path.join(here, 'x')), false);
  // Inside, in a repository of its own: allowed.
  const own = mkdir(path.join(base, 'own'));
  spawnSync('git', ['init', '-q'], { cwd: own, env: process.env });
  assert.equal(gitWithin(base, mkdir(path.join(own, 'sub'))), path.join(own, 'sub'));
  // A root that is itself inside a repository (TMPDIR in a checkout): its directories are in another repository.
  const nested = mkdir(path.join(own, 'tests-root'));
  assert.throws(() => assertNoRepositoryAround(nested), /inside the git repository/);
  assert.throws(() => gitWithin(nested, mkdir(path.join(nested, 'sb'))), /in the repository at/);
});
