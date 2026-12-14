// The board client's own logic (src/board), against a fake service (board-fake.ts) on a Unix socket: the connection's
// options and token, idempotency keys and retries after a lost answer, fencing tokens on the claimant's writes,
// run()'s renewal timing and settling, events resuming from the last cursor, wait, and error mapping. No git
// repository, no mascc program, no state directory: the board must not need them.

import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { after, test } from 'node:test';
import { fileURLToPath } from 'node:url';
import * as grpc from '@grpc/grpc-js';
import {
  Board, BoardError, ClaimLostError, CompactedError, ConflictError, connect, CycleError, DEFAULT_REQUESTS, ExhaustedError, ForbiddenError, InternalError,
  InvalidError, NotClaimableError, NotFoundError, parseBoardAddress, TerminalError, UnavailableError, UnsupportedError, WrongStateError,
  type BoardEvent,
} from '../src/board/index.js';
import { BOARD_OPTIONS_METADATA } from '../src/board/address.js';
import { BoardOptions, type EventsResponse } from '../src/gen/mascc/board/v1/board.js';
import { Event as PbEvent } from '../src/gen/mascc/board/v1/events.js';
import { Claim as PbClaim, Item as PbItem, TaskState } from '../src/gen/mascc/board/v1/types.js';
import { detail as detailOf, fail, fakeBoard, opened, sleep, stopOwn, type Handlers, type Logged } from './board-fake.js';

const tmp = fs.realpathSync(fs.mkdtempSync(path.join('/tmp', 'mascc-ts-board-')));
const servers: grpc.Server[] = [];
const boards: Board[] = [];
after(() => {
  boards.forEach((b) => b.close());
  servers.forEach((s) => s.forceShutdown());
  fs.rmSync(tmp, { recursive: true, force: true });
});

let n = 0;
/** A fake service on its own socket, and the log of its calls. */
async function serve(h: Handlers): Promise<{ sock: string; log: Logged[]; srv: grpc.Server; addr: string }> {
  const sock = path.join(tmp, `b${++n}`, 'board.sock');
  const log: Logged[] = [];
  const srv = await fakeBoard(sock, h, log, servers);
  return { sock, log, srv, addr: `unix:${sock}` };
}

async function open(addr: string, token?: string, o: Parameters<typeof connect>[2] = {}): Promise<Board> {
  const b = await connect(addr, token, o);
  boards.push(b);
  return b;
}

const calls = (log: Logged[], name?: string) => log.filter((c) => (name ? c.name === name : c.name !== 'open'));

function item(id: string, o: Partial<PbItem> = {}): PbItem {
  return PbItem.fromPartial({ id, kind: 'message', messageKindName: 'note', channel: 'dev', thread: id, seq: 1, revision: 8, tier: 2, ...o });
}

function task(id: string, state = TaskState.TASK_STATE_CLAIMED): PbItem {
  return PbItem.fromPartial({ id, kind: 'task', channel: 'dev', thread: id, title: 't', task: { state, maxAttempts: 3 } });
}

function claim(t: string, token: number, renewAfterMs = 60_000): PbClaim {
  return PbClaim.fromPartial({ id: `cl-${t}-${token}`, task: t, token, leaseMs: Math.round(renewAfterMs * 1.25), renewAfterMs, holder: { principal: 'ada', profile: 'fx' } });
}

const ok = (r: unknown) => (_c: unknown, cb: grpc.sendUnaryData<unknown>) => cb(null, r);

test('addresses: unix:<path>, or <host>:<port> over TLS; anything else is InvalidError', async () => {
  assert.deepEqual(parseBoardAddress('unix:/tmp/x/board.sock'), { kind: 'unix', path: '/tmp/x/board.sock' });
  assert.deepEqual(parseBoardAddress('unix:///tmp/x/board.sock'), { kind: 'unix', path: '/tmp/x/board.sock' });
  assert.deepEqual(parseBoardAddress('board.example.com:7443'), { kind: 'tcp', host: 'board.example.com', port: 7443 });
  assert.deepEqual(parseBoardAddress('https://[::1]:7443/'), { kind: 'tcp', host: '::1', port: 7443 });
  for (const bad of ['', 'unix:', 'example.com', 'host:0', 'host:99999', '/a/path']) assert.throws(() => parseBoardAddress(bad), /not a board address/, bad);
  await assert.rejects(connect('nowhere'), (e) => e instanceof InvalidError && e.reason === 'address');
});

test('connect: Open checks the options; every call carries them and the token; hello says who serves and who the caller is', async () => {
  const { addr, log } = await serve({ channels: ok({ header: { revision: 9, cursor: 'c9' }, channels: [{ name: 'dev', lastSeq: 3, unread: 1, mentions: 0, direct: false }] }) });
  const b = await open(addr, 'tok-1', { project: 'demo', board: 'main', profile: 'fx', client: 'test/1' });
  assert.equal(b.hello.project, 'demo');
  assert.deepEqual(b.hello.caller, { principal: 'ada', profile: 'fx', kind: 'person' });
  assert.equal(b.hello.tier, 'agent');
  assert.equal(b.hello.cursor, 'c7');
  const ch = await b.channels();
  assert.deepEqual(ch.channels, [{ name: 'dev', lastSeq: 3, unread: 1, mentions: 0, direct: false }]);
  assert.equal(ch.cursor, 'c9');
  // `service` (BoardOptions.service, spec/board.md §3.2, §10.3) is decoded as undefined when the client names none.
  const want = { project: 'demo', board: 'main', profile: 'fx', client: 'test/1', service: undefined };
  assert.deepEqual(log[0]!.request.options, want, 'Open carries the options');
  for (const c of log) {
    assert.deepEqual(BoardOptions.decode(c.metadata.get(BOARD_OPTIONS_METADATA)[0] as Buffer), want, `${c.name} carries the options`);
    assert.deepEqual(c.metadata.get('authorization'), ['Bearer tok-1'], `${c.name} carries the token`);
  }

  // No token, no options: no authorization; the options say only the client.
  const s2 = await serve({});
  await open(s2.addr);
  assert.deepEqual(s2.log[0]!.metadata.get('authorization'), []);
  assert.equal(s2.log[0]!.request.options.project, undefined);
  assert.match(s2.log[0]!.request.options.client, /^mascc-sdk-ts\//);

  // No server: UnavailableError, transport, not lost (nothing was sent).
  await assert.rejects(connect(`unix:${path.join(tmp, 'none', 'board.sock')}`), (e) => e instanceof UnavailableError && e.transport === true && e.lost === false);
});

test('idempotency keys: a new key per call by default, the caller\'s when given, the generator\'s when set', async () => {
  const { addr, log } = await serve({
    post: (c, cb) => cb(null, { header: { revision: 8, cursor: 'c8', replayed: false }, item: item('i1', { text: c.request.item.text }), duplicate: false, deliveries: [] }),
    createTask: (_c, cb) => cb(null, { header: {}, task: task('t1', TaskState.TASK_STATE_OPEN), edges: [] }),
    claimTask: (_c, cb) => cb(null, { header: {}, task: task('t1'), claim: claim('t1', 11) }),
    link: (_c, cb) => cb(null, { header: {}, edge: { id: 'e1', fromItem: 'a', toItem: 'b', type: 'blocks', blocking: true, revision: 1 }, existed: false }),
    registerSchema: (_c, cb) => cb(null, { header: {}, schema: { name: 's', version: 1, revision: 1 }, existed: false }),
  });
  const b = await open(addr);
  const p = await b.post('dev', 'hello');
  assert.equal(p.item.text, 'hello');
  assert.equal(p.item.messageKind, 'note');
  await b.post('dev', { kind: 'ask', to: ['fx via ada', { principal: 'bob' }], text: 'which port?' });
  await b.post('dev', 'again', { idempotencyKey: 'mine-1' });
  await b.tasks.create('dev', { title: 'a task' });
  await b.tasks.claim('t1');
  await b.tasks.link('a', 'b', 'blocks');
  await b.schemas.register('s', 1, { type: 'object' });
  const keys = calls(log).map((c) => c.request.idempotencyKey as string);
  assert.equal(keys.length, 7);
  assert.ok(keys.every((k) => typeof k === 'string' && k.length > 0 && Buffer.byteLength(k) <= 128), 'every create has a key of at most 128 bytes');
  assert.equal(new Set(keys).size, 7, 'a new key for each call');
  assert.equal(keys[2], 'mine-1');
  const ask = calls(log, 'post')[1]!.request;
  assert.equal(ask.item.messageKindName, 'ask');
  assert.deepEqual(ask.item.to, [{ principal: 'ada', profile: 'fx', kind: '' }, { principal: 'bob', profile: '', kind: '' }]);

  const s2 = await serve({ post: ok({ header: {}, item: item('i2'), deliveries: [] }) });
  let k = 0;
  const b2 = await open(s2.addr, undefined, { idempotencyKey: () => `k-${++k}` });
  await b2.post('dev', 'x');
  await b2.post('dev', 'y');
  assert.deepEqual(calls(s2.log).map((c) => c.request.idempotencyKey), ['k-1', 'k-2']);
});

test('a message kind is an open name, sent and read by name', async () => {
  const { addr, log } = await serve({
    post: (c, cb) => cb(null, { header: {}, item: item('i1', { messageKindName: c.request.item.messageKindName }), duplicate: false, deliveries: [] }),
  });
  const b = await open(addr);
  const p = await b.post('dev', { kind: 'review.ready', text: 'look' });
  assert.equal(p.item.messageKind, 'review.ready');
  const sent = calls(log, 'post')[0]!.request.item;
  assert.equal(sent.messageKindName, 'review.ready');
  const e = await b.post('dev', { kind: 'evidence', text: 'found' });
  assert.equal(e.item.messageKind, 'evidence');
  assert.equal(calls(log, 'post')[1]!.request.item.messageKindName, 'evidence');
  assert.deepEqual(DEFAULT_REQUESTS, { ask: ['answer'], proposal: ['accept', 'reject'] });
});

test('a lost answer: a keyed write is sent again with the same key; an unkeyed write is not, and says it may have been done', async () => {
  const sock = path.join(tmp, 'lost', 'board.sock');
  const log: Logged[] = [];
  let next: Promise<grpc.Server> | null = null;
  await fakeBoard(sock, {
    post: (c) => {
      stopOwn(c);
      next = fakeBoard(sock, { post: (_c2, cb) => cb(null, { header: { replayed: true }, item: item('i1'), deliveries: [] }), edit: (c2) => stopOwn(c2) }, log, servers);
    },
  }, log, servers);
  const b = await open(`unix:${sock}`);
  const r = await b.post('dev', 'once', { idempotencyKey: 'k-lost' });
  assert.equal(r.replayed, true);
  const posts = calls(log, 'post');
  assert.equal(posts.length, 2, 'sent once more');
  assert.deepEqual(posts.map((c) => c.request.idempotencyKey), ['k-lost', 'k-lost'], 'with the same key');
  await next;

  // An edit has no key: lost after it was sent, it is not sent again.
  await assert.rejects(b.edit('i1', { text: 'x' }), (e) => e instanceof UnavailableError && e.reason === 'transport' && e.lost === true && /may have been done/.test(e.message));
  assert.equal(calls(log, 'edit').length, 1);
});

test('claims: the fencing token goes with the claimant\'s writes, and is forgotten when the claim ends or is lost', async () => {
  const { addr, log } = await serve({
    claimTask: (c, cb) => cb(null, { header: {}, task: task(c.request.task ?? 't9'), claim: claim(c.request.task ?? 't9', c.request.task === 't2' ? 22 : 11) }),
    renewClaim: (c, cb) => (c.request.task === 't2' ? fail(cb, grpc.status.FAILED_PRECONDITION, { code: 'claim-lost', reason: 'taken', holder: 'bob', next: 'Stop working on it.' }) : cb(null, { header: {}, claim: claim(c.request.task, c.request.claimToken, 30_000), state: TaskState.TASK_STATE_ACTIVE })),
    reply: (_c, cb) => cb(null, { header: {}, item: item('r1'), deliveries: [] }),
    blockTask: (_c, cb) => cb(null, { header: {}, task: task('t1', TaskState.TASK_STATE_INPUT_REQUIRED), ask: item('a1'), deliveries: [{ actor: { principal: 'ada' }, outcome: 1 }] }),
    unblockTask: ok({ header: {}, task: task('t1') }),
    completeTask: ok({ header: {}, task: task('t1', TaskState.TASK_STATE_DONE), readied: ['t3'] }),
    releaseClaim: ok({ header: {}, task: task('t2', TaskState.TASK_STATE_OPEN) }),
    failTask: ok({ header: {}, task: task('t4', TaskState.TASK_STATE_FAILED) }),
  });
  const b = await open(addr);
  const c = await b.tasks.claim('t1', { leaseMs: 75_000 });
  assert.equal(c.claim.token, 11);
  assert.equal(b.claim('t1')?.token, 11);
  assert.equal(calls(log, 'claimTask')[0]!.request.leaseMs, 75_000);

  const rn = await b.tasks.renew('t1', { progress: 'half', phase: 'active' });
  assert.equal(rn.state, 'active');
  assert.equal(b.claim('t1')?.renewAfterMs, 30_000, 'the renewed claim is kept');
  await b.reply('t1', 'progress note');
  await b.reply('other-thread', 'not the task');
  await b.reply('t1', { kind: 'note', text: 'as myself' }, { claimToken: null });
  const blocked = await b.tasks.block('t1', { kind: 'ask', text: 'which port?' });
  assert.equal(blocked.task.task?.state, 'input_required');
  assert.equal(blocked.deliveries[0]!.outcome, 'woke');
  await b.tasks.unblock('t1');
  const done = await b.tasks.complete('t1', 'all done');
  assert.deepEqual(done.readied, ['t3']);
  assert.equal(b.claim('t1'), undefined, 'settled: forgotten');

  assert.equal(calls(log, 'renewClaim')[0]!.request.claimToken, 11);
  assert.equal(calls(log, 'renewClaim')[0]!.request.progress, 'half');
  assert.deepEqual(calls(log, 'reply').map((x) => x.request.claimToken), [11, undefined, undefined], 'into the task\'s thread only; null: none');
  assert.equal(calls(log, 'blockTask')[0]!.request.claimToken, 11);
  assert.equal(calls(log, 'unblockTask')[0]!.request.claimToken, 11);
  assert.equal(calls(log, 'completeTask')[0]!.request.claimToken, 11);
  assert.equal(calls(log, 'completeTask')[0]!.request.result.text, 'all done');

  // Holding no claim: the holder's calls need a token; complete and fail go as the owner (no token).
  await assert.rejects(b.tasks.renew('t1'), (e) => e instanceof InvalidError && e.reason === 'no-claim');
  assert.equal(calls(log, 'renewClaim').length, 1, 'not sent');
  await b.tasks.fail('t4', { text: 'gave up' });
  assert.equal(calls(log, 'failTask')[0]!.request.claimToken, undefined);

  // claim-lost: thrown with its reason and holder; the claim is forgotten.
  await b.tasks.claim('t2');
  await assert.rejects(b.tasks.renew('t2'), (e) => e instanceof ClaimLostError && e.reason === 'taken' && e.holder === 'bob' && e.next === 'Stop working on it.');
  assert.equal(b.claim('t2'), undefined);
  // An explicit token still works (another process's claim).
  await b.tasks.release('t2', { claimToken: 22, reason: 'handing over' });
  assert.equal(calls(log, 'releaseClaim')[0]!.request.claimToken, 22);
});

test('claims: a task named by its short key (dev-7) finds the claim held on it', async () => {
  const keyed = (state = TaskState.TASK_STATE_CLAIMED) => PbItem.fromPartial({ ...task('t1', state), seq: 7, shortKey: 'dev-7' });
  const { addr, log } = await serve({
    claimTask: (_c, cb) => cb(null, { header: {}, task: keyed(), claim: claim('t1', 11) }),
    renewClaim: (c, cb) => cb(null, { header: {}, claim: claim('t1', c.request.claimToken, 30_000), state: TaskState.TASK_STATE_ACTIVE }),
    completeTask: ok({ header: {}, task: keyed(TaskState.TASK_STATE_DONE), readied: [] }),
  });
  const b = await open(addr);
  const c = await b.tasks.claim('t1');
  assert.equal(c.task.shortKey, 'dev-7');
  assert.equal(b.claim('dev-7')?.token, 11);
  await b.tasks.renew('dev-7', { progress: 'half' });
  await b.tasks.complete('dev-7', 'done');
  assert.equal(calls(log, 'renewClaim')[0]!.request.claimToken, 11);
  assert.equal(calls(log, 'completeTask')[0]!.request.claimToken, 11);
  assert.equal(b.claim('dev-7'), undefined, 'settled: forgotten by key');
  assert.equal(b.claim('t1'), undefined, 'and by id');
});

test('run: renews every renewAfterMs while fn runs (the answer\'s interval), then completes with fn\'s value', async () => {
  // Each renewal waits the interval of the latest answer: the claim's (60 s, so never in this test), then each
  // renewal's. progress() renews at once; its answer shortens the interval to 40 ms (a client still on 60 s would not
  // renew again before fn's deadline); the third renewal's answer lengthens it to 300 ms (a client still on 40 ms
  // would come early), and the fifth's makes it 20 ms (a client that renewed after run settled would show within the
  // 300 ms waited at the end). Measured on the server from its own answer, so only lower bounds: under load a renewal
  // may come late, never early.
  const intervals = [40, 40, 300, 300, 20];
  const renews: number[] = []; // when each renewal came, and so when it was answered
  let reached: () => void = () => {};
  const fifth = new Promise<void>((r) => (reached = r));
  const { addr, log } = await serve({
    claimTask: (_c, cb) => cb(null, { header: {}, task: task('t1'), claim: claim('t1', 5, 60_000) }),
    renewClaim: (c, cb) => {
      renews.push(Date.now());
      const interval = intervals[Math.min(renews.length, intervals.length) - 1]!;
      cb(null, { header: {}, claim: claim('t1', c.request.claimToken, interval), state: TaskState.TASK_STATE_ACTIVE });
      if (renews.length === intervals.length) reached();
    },
    completeTask: ok({ header: {}, task: task('t1', TaskState.TASK_STATE_DONE), readied: [] }),
  });
  const b = await open(addr);
  const r = await b.tasks.run('t1', async (ctx) => {
    assert.equal(ctx.claim.token, 5);
    await ctx.progress('started');
    // Renewing by itself while fn runs: wait for the fifth renewal (about 700 ms; the deadline only for a client
    // that stopped renewing).
    let deadline: NodeJS.Timeout | undefined;
    const late = new Promise<'late'>((r) => (deadline = setTimeout(() => r('late'), 30_000)));
    const got = await Promise.race([fifth, late]);
    clearTimeout(deadline);
    assert.notEqual(got, 'late', `renewals while fn ran: ${renews.length}, want ${intervals.length}`);
    assert.equal(ctx.signal.aborted, false);
    return { text: 'did it', refs: [{ kind: 'commit', value: 'c0ffee' }] };
  });
  assert.equal(r.task.task?.state, 'done');
  assert.equal(r.value.text, 'did it');
  const gaps = renews.slice(1).map((t, i) => t - renews[i]!);
  // Never early: each at least the interval of the answer before it (a timer may fire a millisecond early).
  for (const [i, g] of gaps.entries()) assert.ok(g >= intervals[i]! - 2, `renewal ${i + 2} came ${g} ms after the answer before it, which said ${intervals[i]} ms (${gaps.join(', ')})`);
  const rn = calls(log, 'renewClaim');
  assert.equal(rn[0]!.request.progress, 'started');
  assert.ok(rn.every((c) => c.request.claimToken === 5));
  const done = calls(log, 'completeTask');
  assert.equal(done.length, 1);
  assert.equal(done[0]!.request.claimToken, 5);
  assert.deepEqual(done[0]!.request.result.refs.map((r: { kind: string; value: string }) => [r.kind, r.value]), [['commit', 'c0ffee']]);
  // The last answer said 20 ms: a renewal after run settled would have come by now.
  const after = rn.length;
  await sleep(300);
  assert.equal(calls(log, 'renewClaim').length, after, 'no renewal after it settled');
  assert.equal(after, intervals.length, 'none after fn returned');
});

test('run: fn throws: the task fails with its message, and run rethrows; progress() renews at once', async () => {
  const { addr, log } = await serve({
    claimTask: (_c, cb) => cb(null, { header: {}, task: task('t7'), claim: claim('t7', 70, 10_000) }),
    renewClaim: (_c, cb) => cb(null, { header: {}, claim: claim('t7', 70, 10_000), state: TaskState.TASK_STATE_IN_REVIEW }),
    failTask: ok({ header: {}, task: task('t7', TaskState.TASK_STATE_FAILED) }),
  });
  const b = await open(addr);
  await assert.rejects(b.tasks.run({ readyIn: 'dev/', labels: ['lang=ts'] }, async (ctx) => {
    await ctx.progress('tests written', 'in_review');
    throw new Error('3 tests fail');
  }), /3 tests fail/);
  const cl = calls(log, 'claimTask')[0]!.request;
  assert.equal(cl.readyIn, 'dev/');
  assert.deepEqual(cl.labels, ['lang=ts']);
  const rn = calls(log, 'renewClaim');
  assert.equal(rn.length, 1);
  assert.equal(rn[0]!.request.progress, 'tests written');
  assert.equal(rn[0]!.request.phase, 2);
  const f = calls(log, 'failTask');
  assert.equal(f[0]!.request.claimToken, 70);
  assert.equal(f[0]!.request.result.text, '3 tests fail');
  assert.equal(b.claim('t7'), undefined);
});

test('run: a renewal answered claim-lost aborts the signal; nothing is settled; run rejects with the ClaimLostError', async () => {
  const { addr, log } = await serve({
    claimTask: ok({ header: {}, task: task('t8'), claim: claim('t8', 80, 50) }),
    renewClaim: (_c, cb) => fail(cb, grpc.status.FAILED_PRECONDITION, { code: 'claim-lost', reason: 'canceled' }),
  });
  const b = await open(addr);
  let reason: unknown;
  await assert.rejects(b.tasks.run('t8', async ({ signal }) => {
    await new Promise<void>((resolve) => signal.addEventListener('abort', () => resolve()));
    reason = signal.reason;
    return 'finished anyway';
  }), (e) => e instanceof ClaimLostError && e.reason === 'canceled' && /read its thread/.test(e.next));
  assert.ok(reason instanceof ClaimLostError);
  assert.equal(calls(log, 'completeTask').length + calls(log, 'failTask').length, 0, 'not settled');
  assert.equal(b.claim('t8'), undefined);
});

test('run: a renewal that gets no answer is tried again soon, and the claim is kept', async () => {
  const renews: number[] = [];
  let again: () => void = () => {};
  const retried = new Promise<void>((r) => (again = r));
  const { addr, log } = await serve({
    // A 60 s interval: the first renewal is progress()'s; after its failure, the next comes after renewAfterMs / 8
    // capped at 1 s (a client that waited the whole interval would miss fn's deadline).
    claimTask: ok({ header: {}, task: task('t5'), claim: claim('t5', 50, 60_000) }),
    renewClaim: (_c, cb) => {
      renews.push(Date.now());
      if (renews.length === 1) return fail(cb, grpc.status.RESOURCE_EXHAUSTED, { code: 'exhausted', reason: 'rate', retryAfterMs: 10 });
      cb(null, { header: {}, claim: claim('t5', 50, 100), state: TaskState.TASK_STATE_ACTIVE });
      again();
    },
    completeTask: ok({ header: {}, task: task('t5', TaskState.TASK_STATE_DONE), readied: [] }),
  });
  const b = await open(addr);
  const errors: unknown[] = [];
  await b.tasks.run('t5', async (ctx) => {
    await ctx.progress('started').catch(() => {});
    // fn runs until the renewal after the failure came (the deadline only for a client that stopped renewing).
    let deadline: NodeJS.Timeout | undefined;
    const late = new Promise<'late'>((r) => (deadline = setTimeout(() => r('late'), 30_000)));
    const got = await Promise.race([retried, late]);
    clearTimeout(deadline);
    assert.notEqual(got, 'late', `renewed again after the failure: ${renews.length}`);
    assert.equal(ctx.signal.aborted, false);
    assert.equal(b.claim('t5')?.token, 50, 'the claim is kept');
  }, { onRenewError: (e) => errors.push(e) });
  assert.equal(errors.length, 1);
  assert.ok(errors[0] instanceof ExhaustedError && errors[0].retryAfterMs === 10);
  // Tried again after a pause (60 s / 8, capped at 1 s), not at once (and, by fn's deadline, well before 60 s).
  assert.ok(renews[1]! - renews[0]! >= 998, `tried again ${renews[1]! - renews[0]!} ms after the failure`);
  const done = calls(log, 'completeTask');
  assert.equal(done.length, 1);
  assert.equal(done[0]!.request.claimToken, 50);
});

function ev(cursor: string, type = 'mascc.board.item.posted.v1'): EventsResponse {
  return { event: PbEvent.fromPartial({ id: `ev-${cursor}`, type, cursor, revision: Number(cursor.slice(1)), channel: 'dev', item: item(`i-${cursor}`) }) };
}

test('events: an async iterator that resumes from the last cursor after the connection is lost', async () => {
  const sock = path.join(tmp, 'events', 'board.sock');
  const log: Logged[] = [];
  const second = { started: false };
  let next: Promise<grpc.Server> | null = null;
  await fakeBoard(sock, {
    events: (call: grpc.ServerWritableStream<any, EventsResponse>) => {
      call.write({ started: { cursor: 'c0', fromCurrent: false } });
      call.write(ev('c1'));
      call.write(ev('c2'));
      call.write({ progress: { cursor: 'c3', revision: 3 } });
      setTimeout(() => {
        stopOwn(call);
        next = fakeBoard(sock, {
          events: (c2: grpc.ServerWritableStream<any, EventsResponse>) => {
            second.started = true;
            c2.write({ started: { cursor: c2.request.cursor, fromCurrent: false } });
            c2.write(ev('c4'));
          },
        }, log, servers);
      }, 50);
    },
  }, log, servers);
  const b = await open(`unix:${sock}`);
  const stream = b.events('c0', { channels: ['dev'], taskStates: ['done'] }, { progressMs: 500 });
  const got: BoardEvent[] = [];
  for await (const e of stream) {
    got.push(e);
    if (got.length === 3) break;
  }
  assert.deepEqual(got.map((e) => e.cursor), ['c1', 'c2', 'c4'], 'nothing twice, nothing missed');
  assert.equal(got[0]!.item?.id, 'i-c1');
  const reqs = calls(log, 'events').map((c) => c.request);
  assert.equal(reqs.length, 2);
  assert.equal(reqs[0].cursor, 'c0');
  assert.deepEqual(reqs[0].filter.channels, ['dev']);
  assert.deepEqual(reqs[0].filter.taskStates, [TaskState.TASK_STATE_DONE]);
  assert.equal(reqs[0].progressMs, 500);
  assert.equal(reqs[1].cursor, 'c3', 'from the last cursor it saw (a progress counts)');
  assert.equal(stream.cursor, 'c4');
  assert.ok(second.started);
  await next;
});

test('events: after a gap it opens again from resume_from; a server error ends the iteration with it', async () => {
  let opens = 0;
  const { addr, log } = await serve({
    events: (call: grpc.ServerWritableStream<any, EventsResponse>) => {
      opens++;
      if (opens === 1) {
        call.write({ started: { cursor: call.request.cursor, fromCurrent: false } });
        call.write(ev('c1'));
        call.write({ gap: { resumeFrom: 'c1', reason: 'slow' } });
        call.end();
      } else if (opens === 2) {
        call.write({ started: { cursor: call.request.cursor, fromCurrent: false } });
        call.write(ev('c2'));
        call.end();
      } else {
        call.emit('error', { code: grpc.status.OUT_OF_RANGE, details: 'compacted', metadata: detailOf({ code: 'compacted', oldestCursor: 'c100' }) });
      }
    },
  });
  const b = await open(addr);
  const got: string[] = [];
  const stream = b.events();
  assert.equal(await stream.started, 'c7', 'started: the cursor of the first answer');
  await assert.rejects((async () => {
    for await (const e of stream) got.push(e.cursor);
  })(), (e) => e instanceof CompactedError && e.oldestCursor === 'c100');
  assert.deepEqual(got, ['c1', 'c2']);
  const reqs = calls(log, 'events').map((c) => c.request.cursor);
  assert.deepEqual(reqs, ['c7', 'c1', 'c2'], "no cursor: from Open's cursor (the log's end); then resume_from; then the last cursor");
  // A stream that ends before it started: `started` rejects with that error; closed before: with `unavailable`.
  const failing = b.events('c9');
  await assert.rejects(failing.started, (e) => e instanceof CompactedError);
  const closed = b.events('c9');
  closed.close();
  await assert.rejects(closed.started, (e) => (e as { code?: string }).code === 'unavailable');
});

test("events without a cursor: from Open's cursor; a drop before the first event, or before started, loses nothing, at every reconnect", { timeout: 15_000 }, async () => {
  // Each Events call: append events first (written while the client is not connected), then `started` (unless
  // beforeStarted), at most `events` events (null: all, and the stream stays open), then a drop.
  const plans: Array<{ append: number; beforeStarted?: boolean; events: number | null }> = [
    { append: 2, beforeStarted: true, events: null }, { append: 1, events: 0 }, { append: 1, events: 2 }, { append: 1, events: null },
  ];
  let rev = 5;
  const { addr, log } = await serve({
    open: (_c, cb) => cb(null, { ...opened(), header: { revision: rev, cursor: `c${rev}`, replayed: false } }),
    events: (call: grpc.ServerWritableStream<any, EventsResponse>) => {
      const p = plans.shift() ?? { append: 0, events: null };
      rev += p.append;
      const from = call.request.cursor === undefined ? rev : Number(call.request.cursor.slice(1));
      if (!p.beforeStarted) {
        call.write({ started: { cursor: `c${from}`, fromCurrent: call.request.cursor === undefined } });
        for (let r = from + 1, n = 0; r <= rev && (p.events === null || n < p.events); r++, n++) call.write(ev(`c${r}`));
      }
      if (p.beforeStarted || p.events !== null) setTimeout(() => call.emit('error', { code: grpc.status.UNAVAILABLE, details: 'the connection was lost' }), 20);
    },
  });
  const b = await open(addr);
  const stream = b.events();
  const got: string[] = [];
  for await (const e of stream) {
    got.push(e.cursor);
    if (got.length === 5) break;
  }
  assert.deepEqual(got, ['c6', 'c7', 'c8', 'c9', 'c10'], 'every event after the open, once, in order');
  assert.deepEqual(calls(log, 'events').map((c) => c.request.cursor), ['c5', 'c5', 'c5', 'c7'], 'every subscription names a cursor');
});

test('wait: the filter, cursor and timeout; a long-poll the transport dropped is sent again with the same cursor', async () => {
  const sock = path.join(tmp, 'wait', 'board.sock');
  const log: Logged[] = [];
  let next: Promise<grpc.Server> | null = null;
  await fakeBoard(sock, {
    wait: (c) => {
      stopOwn(c);
      next = fakeBoard(sock, { wait: ok({ header: { revision: 12 }, events: [ev('c12').event], cursor: 'c12', timedOut: false }) }, log, servers);
    },
  }, log, servers);
  const b = await open(`unix:${sock}`);
  const r = await b.wait({ threads: ['t1'], types: ['mascc.board.task.state.v1'], toMe: true, authors: ['fx via ada'], kinds: ['ask', 'task'] }, 'c10', 2000, { limit: 5 });
  assert.deepEqual(r.events.map((e) => e.cursor), ['c12']);
  assert.equal(r.cursor, 'c12');
  assert.equal(r.timedOut, false);
  const reqs = calls(log, 'wait').map((c) => c.request);
  assert.equal(reqs.length, 2);
  for (const q of reqs) {
    assert.equal(q.cursor, 'c10');
    assert.equal(q.timeoutMs, 2000);
    assert.equal(q.limit, 5);
    assert.deepEqual(q.filter.threads, ['t1']);
    assert.equal(q.filter.toMe, true);
    assert.deepEqual(q.filter.authors, ['fx via ada']);
    assert.deepEqual(q.filter.kinds, ['ask', 'task']);
  }
  await next;
});

test('errors: one class per code, with its reason, next step and fields; unknown codes are internal; no detail is the transport', async () => {
  const cases: Array<[string, grpc.status, object, (e: unknown) => boolean]> = [
    ['invalid', grpc.status.INVALID_ARGUMENT, { reason: 'reserved-label' }, (e) => e instanceof InvalidError && e.reason === 'reserved-label'],
    ['not-found', grpc.status.NOT_FOUND, { reason: 'item' }, (e) => e instanceof NotFoundError],
    ['conflict', grpc.status.ABORTED, { reason: 'revision', currentRevision: 41 }, (e) => e instanceof ConflictError && e.currentRevision === 41],
    ['conflict', grpc.status.ABORTED, { reason: 'newer', newer: ['i2', 'i3'] }, (e) => e instanceof ConflictError && e.newer?.join() === 'i2,i3'],
    ['conflict', grpc.status.ABORTED, { reason: 'label-mismatch', labels: { status: 'open' } }, (e) => e instanceof ConflictError && e.labels?.status === 'open'],
    ['not-claimable', grpc.status.FAILED_PRECONDITION, { reason: 'claimed', holder: 'bob' }, (e) => e instanceof NotClaimableError && e.holder === 'bob'],
    ['wrong-state', grpc.status.FAILED_PRECONDITION, { reason: 'open', state: 'open' }, (e) => e instanceof WrongStateError && e.state === 'open'],
    ['terminal', grpc.status.FAILED_PRECONDITION, { reason: 'done', state: 'done' }, (e) => e instanceof TerminalError && e.state === 'done'],
    ['cycle', grpc.status.FAILED_PRECONDITION, { path: ['a', 'b', 'a'] }, (e) => e instanceof CycleError && e.path?.length === 3],
    ['forbidden', grpc.status.PERMISSION_DENIED, { reason: 'post', verb: 'post', channel: 'ops', decidedBy: 'g1' }, (e) => e instanceof ForbiddenError && e.verb === 'post' && e.decidedBy === 'g1'],
    ['exhausted', grpc.status.RESOURCE_EXHAUSTED, { reason: 'rate', retryAfterMs: 250 }, (e) => e instanceof ExhaustedError && e.retryAfterMs === 250],
    ['brand-new', grpc.status.UNKNOWN, { reason: 'x' }, (e) => e instanceof InternalError && e.code === 'internal' && e.serverCode === 'brand-new'],
  ];
  let i = 0;
  const { addr } = await serve({
    label: (_c, cb) => {
      const [code, status, fields] = cases[i]!;
      fail(cb, status, { code, message: `failed: ${code}`, revision: 40, ...fields });
    },
    delete: (_c, cb) => cb({ code: grpc.status.INTERNAL, details: 'no detail' }),
  });
  const b = await open(addr);
  for (i = 0; i < cases.length; i++) {
    const [code, , , check] = cases[i]!;
    await assert.rejects(b.label('i1', { set: { a: '1' } }), (e) => {
      assert.ok(e instanceof BoardError, `${code}: a BoardError`);
      assert.equal(e.revision, 40);
      assert.ok(e.next.length > 0, `${code}: a next step`);
      assert.match(e.message, /failed: /);
      return check(e);
    }, code);
  }
  // A part the server has not built.
  await assert.rejects(b.inbox(), (e) => e instanceof UnsupportedError && e.reason === 'not-built');
  // A status without the detail: the transport's (no answer).
  await assert.rejects(b.delete('i1'), (e) => e instanceof UnavailableError && e.transport === true);
});

test('label: set, unset and expectations as a compare-and-set; get, read from the start, a page of threads', async () => {
  const { addr, log } = await serve({
    label: ok({ header: {}, item: item('i1', { labels: { status: 'doing' } }) }),
    read: ok({ header: { cursor: 'c5' }, items: [item('root')], more: true }),
    getItem: ok({ header: { cursor: 'c6' }, item: item('r1', { thread: 'root', replyTo: 'root' }) }),
    threads: ok({ header: { cursor: 'c7' }, threads: [{ root: item('root'), replies: 1 }], more: true, next: 'c3' }),
  });
  const b = await open(addr);
  const r = await b.label('i1', { set: { status: 'doing' }, unset: ['blocked'], expect: { status: 'open', owner: null }, ifRevision: 3 });
  assert.deepEqual(r.item.labels, { status: 'doing' });
  const q = calls(log, 'label')[0]!.request;
  assert.deepEqual(q.expect.map((x: { key: string; value?: string; unset?: boolean }) => [x.key, x.value, x.unset]), [['status', 'open', undefined], ['owner', undefined, true]]);
  assert.equal(q.ifRevision, 3);
  const reply = await b.get('r1');
  assert.equal(reply.id, 'r1');
  assert.equal(reply.replyTo, 'root');
  assert.deepEqual(calls(log, 'getItem').map((c) => c.request.item), ['r1']);
  const first = await b.read({ thread: 'root' }, { fromStart: true, limit: 1 });
  assert.equal(first.more, true);
  assert.deepEqual(calls(log, 'read').map((c) => [c.request.thread, c.request.fromStart, c.request.limit]), [['root', true, 1]]);
  const page = await b.threads('dev', { limit: 1 });
  assert.equal(page.next, 'c3');
  assert.equal(page.more, true);
});

test('read state and following per thread: markRead, follow, unfollow, and unread counts in threads and inbox', async () => {
  const { addr, log } = await serve({
    markRead: ok({ header: { revision: 4, cursor: 'c4' }, thread: 'root', channel: 'dev', cursor: 'c3', unread: 0 }),
    follow: ok({ header: { cursor: 'c5' }, thread: 'root', channel: 'dev', following: true, reason: 'follow' }),
    unfollow: ok({ header: { cursor: 'c6' }, thread: 'root', channel: 'dev', following: false }),
    threads: ok({ header: { cursor: 'c7' }, threads: [{ root: item('root'), replies: 2, last: item('r2'), unread: 2, following: true }] }),
    inbox: ok({ header: { cursor: 'c8' }, following: [{ root: item('root'), replies: 2, last: item('r2'), unread: 1, following: true }] }),
  });
  const b = await open(addr);
  const r = await b.markRead('r1', 'c3');
  assert.deepEqual([r.thread, r.channel, r.cursor, r.unread, r.cursor], ['root', 'dev', 'c3', 0, 'c3']);
  await b.markRead('root');
  assert.deepEqual(calls(log, 'markRead').map((c) => [c.request.thread, c.request.cursor]), [['r1', 'c3'], ['root', undefined]]);
  const f = await b.follow('root');
  assert.deepEqual([f.following, f.reason], [true, 'follow']);
  const u = await b.unfollow('root');
  assert.deepEqual([u.following, u.reason], [false, null]);
  assert.deepEqual(calls(log, 'follow').map((c) => c.request.thread), ['root']);
  assert.deepEqual(calls(log, 'unfollow').map((c) => c.request.thread), ['root']);
  const t = (await b.threads('dev')).threads[0]!;
  assert.deepEqual([t.unread, t.following, t.last?.id], [2, true, 'r2']);
  const i = await b.inbox();
  assert.deepEqual(i.following.map((x) => [x.root?.id, x.unread, x.following]), [['root', 1, true]]);
});

test('the board is separate from awareness: neither imports the other', () => {
  const dist = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', 'src');
  const imports = (f: string) => [...fs.readFileSync(f, 'utf8').matchAll(/(?:^|\n)\s*(?:import|export)[^'"]*?from\s+['"]([^'"]+)['"]/g)].map((m) => m[1]!);
  for (const f of fs.readdirSync(path.join(dist, 'board')).filter((x) => x.endsWith('.js'))) {
    for (const i of imports(path.join(dist, 'board', f))) {
      const ok2 = i.startsWith('./') || i.startsWith('../gen/mascc/board/') || i.startsWith('../gen/google/') || i.startsWith('node:') || i.startsWith('@grpc/') || i.startsWith('@bufbuild/');
      assert.ok(ok2, `board/${f} imports ${i}`);
    }
  }
  const boardGen = path.join(dist, 'gen', 'mascc', 'board', 'v1');
  for (const f of fs.readdirSync(boardGen).filter((x) => x.endsWith('.js'))) {
    for (const i of imports(path.join(boardGen, f))) assert.ok(!i.includes('/v1/') || i.startsWith('../../board/') || i.startsWith('./'), `gen board/${f} imports ${i}`);
  }
  for (const f of fs.readdirSync(dist).filter((x) => x.endsWith('.js'))) {
    for (const i of imports(path.join(dist, f))) assert.ok(!i.includes('board'), `${f} (awareness) imports ${i}`);
  }
});
