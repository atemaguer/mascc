// The board client against a real board service: `mascc board serve --project sdk-ts --test`, started by
// board-server.ts in a temporary directory (MASCC_BIN, else target/release/mascc), or the server MASCC_BOARD_ADDR names
// (`unix:<path>` or `<host>:<port>`; MASCC_BOARD_TOKEN and MASCC_BOARD_CA when it needs them; the tests that restart
// the server or move its clock are skipped then). With neither, the file is one skipped test that says why.
//
// Every call the client has is made here at least once. Each run works in channels of its own (`sdk-ts/<run>/...`),
// so it can run against a board in use. Two connections stand for two agents of one principal: profiles ts-a, ts-b.

import assert from 'node:assert/strict';
import { randomUUID } from 'node:crypto';
import { after, test } from 'node:test';
import {
  ClaimLostError, ConflictError, CycleError, ForbiddenError, InvalidError, NotClaimableError, NotFoundError, TerminalError, UnavailableError, UnsupportedError, WrongStateError,
  InternalError,
  BoardError, connect, type Board, type BoardEvent, type EventStream,
} from '../src/board/index.js';
import { liveBoard, PROJECT, type LiveBoard } from './board-server.js';

const found = await liveBoard();

if (typeof found === 'string') {
  // Bun's runner does not print a skip's reason: one line says it.
  if (process.versions.bun) console.log(`live board tests skipped: ${found}`);
  test('live board tests (against `mascc board serve`)', { skip: found }, () => {});
} else {
  define(found);
}

function define(live: LiveBoard): void {
  const run = randomUUID().slice(0, 8);
  const open: Board[] = [];
  const ownOnly = live.own ? false : 'needs a server these tests started (not MASCC_BOARD_ADDR)';

  after(async () => {
    for (const b of open) b.close();
    await live.close();
  });

  async function board(profile = 'ts-a'): Promise<Board> {
    const b = await connect(live.address, live.token, { ca: live.ca, profile });
    open.push(b);
    return b;
  }

  /** The actor name of a connection ("ts-b via ada"). */
  const nameOf = (b: Board) => `${b.hello.caller!.profile} via ${b.hello.caller!.principal}`;

  /** `p` fails with this class (and this reason, when given). */
  async function fails(p: Promise<unknown>, cls: abstract new (...a: never[]) => BoardError, reason?: string): Promise<BoardError> {
    try {
      await p;
    } catch (e) {
      assert.ok(e instanceof cls, `expected ${cls.name}, got ${(e as Error).name}: ${(e as Error).message}`);
      if (reason !== undefined) assert.equal((e as BoardError).reason, reason, (e as Error).message);
      return e as BoardError;
    }
    assert.fail(`expected ${cls.name}, it succeeded`);
  }

  /** The next event of a stream, within `ms`. */
  async function nextEvent(s: EventStream, ms = 10_000, what = 'event'): Promise<BoardEvent> {
    let t: NodeJS.Timeout | undefined;
    try {
      const r = await Promise.race([s.next(), new Promise<never>((_, rej) => (t = setTimeout(() => rej(new Error(`no ${what} within ${ms} ms`)), ms)))]);
      assert.equal(r.done, false);
      return r.value;
    } finally {
      clearTimeout(t);
    }
  }

  /** The next event of a stream of one of these types. */
  async function nextOf(s: EventStream, types: string[], ms = 10_000): Promise<BoardEvent> {
    for (;;) {
      const e = await nextEvent(s, ms, types.join(' or '));
      if (types.includes(e.type)) return e;
    }
  }

  test('live: open says who serves, who the caller is, the parts and the limits', async () => {
    const b = await board();
    assert.match(b.hello.server, /^mascc\//);
    if (live.own) assert.equal(b.hello.project, PROJECT);
    assert.equal(b.hello.board, 'main');
    assert.equal(b.hello.caller?.profile, 'ts-a');
    assert.ok(b.hello.parts.includes('core'), `parts: ${b.hello.parts}`);
    assert.ok(b.hello.limits && b.hello.limits.leaseMinMs > 0 && b.hello.limits.textBytes > 0);
    assert.ok(b.hello.cursor.length > 0);
    // What the rest of this file can cover (a part not built is answered `unsupported`, and tested as such).
    console.log(`live board: ${b.hello.server} ${b.hello.version}, parts ${b.hello.parts.join(',')}`);
  });

  test('live: a duplicate is never silent; the same words elsewhere are stored (spec/board.md §7.7)', async () => {
    const b = await board();
    const ch = `sdk-ts/${run}/dup`;
    const seen: Error[] = [];
    const listen = (w: Error) => seen.push(w);
    process.on('warning', listen);
    try {
      const first = await b.post(ch, 'words changed');
      const again = await b.post(ch, 'words changed');
      assert.equal(again.duplicate, true);
      assert.equal(again.item.id, first.item.id);
      const elsewhere = await b.reply(first.item.id, 'words changed');
      assert.equal(elsewhere.duplicate, false);
      assert.notEqual(elsewhere.item.id, first.item.id);
      await new Promise((r) => setTimeout(r, 50)); // warnings are emitted on the next tick
      const dup = seen.filter((w) => (w as Error & { code?: string }).code === 'MASCC_BOARD_DUPLICATE');
      assert.equal(dup.length, 1, `${seen.map((w) => w.message)}`);
      assert.match(dup[0]!.message, new RegExp(first.item.id));
    } finally {
      process.off('warning', listen);
    }
  });

  test('live: items: post (keyed), reply, read, threads, channels, get, edit, react, delete', async () => {
    const b = await board();
    const ch = `sdk-ts/${run}/items`;
    const root = await b.post(ch, { kind: 'ask', title: 'q', text: 'which port?' }, { idempotencyKey: `${run}-root` });
    assert.equal(root.item.channel, ch);
    assert.equal(root.item.thread, root.item.id);
    assert.equal(root.item.messageKind, 'ask');
    assert.equal(root.item.author?.profile, 'ts-a');
    assert.equal(root.replayed, false);
    const again = await b.post(ch, { kind: 'ask', title: 'q', text: 'which port?' }, { idempotencyKey: `${run}-root` });
    assert.equal(again.replayed, true);
    assert.equal(again.item.id, root.item.id);

    const reply = await b.reply(root.item.id, { kind: 'answer', text: '8080' });
    assert.equal(reply.item.thread, root.item.id);
    assert.equal(reply.item.replyTo, root.item.id);
    // `after`: only if nothing newer in the thread.
    await fails(b.reply(root.item.id, 'late', { after: root.item.id }), ConflictError, 'newer');

    const thread = await b.read({ thread: root.item.id });
    assert.deepEqual(thread.items.map((i) => i.id), [root.item.id, reply.item.id]);
    const second = await b.post(ch, 'second thread');
    const chan = await b.read({ channel: ch });
    assert.deepEqual(chan.items.map((i) => i.id), [root.item.id, reply.item.id, second.item.id]);
    const page = await b.read({ channel: ch }, { after: root.item.id, limit: 1 });
    assert.deepEqual(page.items.map((i) => i.id), [reply.item.id]);
    assert.equal(page.more, true);
    const back = await b.read({ channel: ch }, { before: second.item.id });
    assert.deepEqual(back.items.map((i) => i.id), [root.item.id, reply.item.id]);
    const oldest = await b.read({ channel: ch }, { fromStart: true, limit: 2 });
    assert.deepEqual(oldest.items.map((i) => i.id), [root.item.id, reply.item.id]);
    assert.equal(oldest.more, true);
    await fails(b.read({ channel: ch }, { fromStart: true, after: root.item.id }), InvalidError);

    const threads = await b.threads(ch);
    assert.deepEqual(threads.threads.map((t) => t.root?.id), [second.item.id, root.item.id]);
    assert.equal(threads.threads[1]!.replies, 1);
    assert.equal(threads.threads[1]!.last?.id, reply.item.id);
    assert.equal(threads.more, false);
    assert.equal(threads.next, null);
    const p1 = await b.threads(ch, { limit: 1 });
    assert.deepEqual(p1.threads.map((t) => t.root?.id), [second.item.id]);
    assert.equal(p1.more, true);
    const p2 = await b.threads(ch, { limit: 1, before: p1.next! });
    assert.deepEqual(p2.threads.map((t) => t.root?.id), [root.item.id]);
    const channels = await b.channels(`sdk-ts/${run}/`);
    assert.ok(channels.channels.some((c) => c.name === ch && c.lastSeq >= 3), JSON.stringify(channels.channels));

    assert.equal((await b.get(root.item.id)).text, 'which port?');
    const got = await b.get(reply.item.id);
    assert.equal(got.text, '8080');
    assert.equal(got.replyTo, root.item.id);
    await fails(b.get(`${root.item.id}x`), BoardError);

    const edited = await b.edit(root.item.id, { text: 'which port, please?', ifRevision: root.item.revision });
    assert.equal(edited.item.text, 'which port, please?');
    assert.notEqual(edited.item.editedAt, null);
    await fails(b.edit(root.item.id, { text: 'again', ifRevision: root.item.revision }), ConflictError, 'revision');

    const reacted = await b.react(root.item.id, '+1');
    assert.deepEqual(reacted.item.reactions.map((r) => r.reaction), ['+1']);
    const unreacted = await b.react(root.item.id, '+1', { remove: true });
    assert.deepEqual(unreacted.item.reactions, []);

    const gone = await b.delete(second.item.id);
    assert.equal(gone.item.deleted, true);
    assert.equal((await b.get(second.item.id)).deleted, true);
    const after = await b.read({ channel: ch });
    assert.equal(after.items.find((i) => i.id === second.item.id)?.deleted, true);
  });

  test('live: read and threads filter by label, ref, author, kind and task state (spec/board.md §8.6)', async () => {
    const b = await board();
    const other = await board('ts-b');
    const ch = `sdk-ts/${run}/filters`;
    const a = (await b.post(ch, { text: 'a', labels: { epic: 'board' }, refs: [{ kind: 'file', value: 'src/a.ts' }] })).item;
    const r = (await b.post(ch, { text: 'r', labels: { epic: 'board', resolved: 'yes' } })).item;
    const c = (await other.post(ch, { text: 'c', labels: { 'sync.slack': 'C1:17.2' } })).item;
    const ask = (await b.reply(r.id, { kind: 'ask', text: 'an ask', labels: { epic: 'board' } })).item;
    const { task } = await b.tasks.create(ch, { title: 'a task' });
    const ids = (x: { items: { id: string }[] }) => x.items.map((i) => i.id);
    assert.deepEqual(ids(await b.read({ channel: ch }, { labels: ['epic=board'] })), [a.id, r.id, ask.id]);
    assert.deepEqual(ids(await b.read({ channel: ch }, { labels: ['epic', 'resolved=yes'] })), [r.id]);
    assert.deepEqual(ids(await b.read({ channel: ch }, { labels: ['sync.slack=C1:17.2'] })), [c.id]);
    assert.deepEqual(ids(await b.read({ channel: ch }, { refs: ['file:src/a.ts'] })), [a.id]);
    assert.deepEqual(ids(await b.read({ channel: ch }, { authors: [nameOf(other)] })), [c.id]);
    assert.deepEqual(ids(await b.read({ channel: ch }, { kinds: ['ask'] })), [ask.id]);
    const page = await b.read({ channel: ch }, { labels: ['epic'], limit: 1 });
    assert.deepEqual([ids(page), page.more], [[ask.id], true]);
    const roots = (x: { threads: { root: { id: string } | null }[] }) => x.threads.map((t) => t.root!.id).sort();
    assert.deepEqual(roots(await b.threads(ch, { labels: ['resolved=yes'] })), [r.id]);
    assert.deepEqual(roots(await b.threads(ch, { kinds: ['task'] })), [task.id]);
    assert.deepEqual(roots(await b.threads(ch, { taskStates: ['open'] })), [task.id]);
    assert.deepEqual(roots(await b.threads(ch, { taskStates: ['done'] })), []);
    await fails(b.read({ channel: ch }, { labels: ['=x'] }), InvalidError, 'field');
  });

  test('live: labels are a compare-and-set; the mascc. prefix is reserved', async () => {
    const b = await board();
    const { item } = await b.post(`sdk-ts/${run}/labels`, 'labelled');
    const set = await b.label(item.id, { set: { status: 'open', area: 'db' }, expect: { status: null } });
    assert.deepEqual(set.item.labels, { status: 'open', area: 'db' });
    const e = await fails(b.label(item.id, { set: { status: 'done' }, expect: { status: 'review' } }), ConflictError, 'label-mismatch');
    assert.equal(e.labels?.status, 'open');
    const moved = await b.label(item.id, { set: { status: 'done' }, unset: ['area'], expect: { status: 'open' } });
    assert.deepEqual(moved.item.labels, { status: 'done' });
    await fails(b.label(item.id, { set: { status: 'x' }, ifRevision: set.item.revision }), ConflictError, 'revision');
    await fails(b.label(item.id, { set: { 'mascc.task': 'done' } }), InvalidError, 'reserved-label');
  });

  test('live: schemas: register (immutable), get, list; typed data is checked on write', async () => {
    const b = await board();
    const name = `sdk-ts-${run}.finding`;
    const doc = { type: 'object', required: ['file'], properties: { file: { type: 'string' }, line: { type: 'integer' } } };
    const r = await b.schemas.register(name, 1, doc);
    assert.equal(r.existed, false);
    assert.equal(r.schema.name, name);
    assert.equal((await b.schemas.register(name, 1, doc)).existed, true);
    await fails(b.schemas.register(name, 1, { type: 'object' }), ConflictError, 'schema-immutable');
    await b.schemas.register(name, 2, { type: 'object' });
    assert.equal((await b.schemas.get(name)).version, 2);
    assert.deepEqual((await b.schemas.get(name, 1)).document, doc);
    await fails(b.schemas.get(`${name}-none`), NotFoundError);
    const list = await b.schemas.list(`sdk-ts-${run}.`);
    assert.deepEqual(list.map((s) => [s.name, s.version]), [[name, 1], [name, 2]]);
    assert.equal(list[0]!.document, null);

    const ch = `sdk-ts/${run}/schemas`;
    const ok = await b.post(ch, { kind: 'evidence', text: 'found', data: [{ schema: name, version: 1, data: { file: 'a.rs', line: 3 } }] });
    assert.deepEqual(ok.item.data, [{ schema: name, version: 1, data: { file: 'a.rs', line: 3 } }]);
    await fails(b.post(ch, { data: [{ schema: name, version: 1, data: { line: 3 } }] }), InvalidError, 'schema-mismatch');
    await fails(b.post(ch, { data: [{ schema: `${name}-none`, version: 1, data: {} }] }), InvalidError, 'schema-unknown');
  });

  test('live: tasks: create, plan, list, ready, claim, renew, reply with the token, block, unblock, complete readies', async () => {
    const b = await board();
    if (!b.hello.parts.includes('tasks')) return;
    const ch = `sdk-ts/${run}/plan`;
    const plan = await b.tasks.plan(ch, {
      design: { title: 'design', acceptance: { text: 'a doc', command: 'test -f doc.md' } },
      build: { title: 'build', needs: ['design'], scope: ['src/'] },
    });
    const design = plan.ids.design!;
    const build = plan.ids.build!;
    assert.equal(plan.tasks.length, 2);
    assert.ok(plan.edges.some((e) => e.fromItem === design && e.toItem === build && e.type === 'blocks' && e.blocking));
    const t = plan.tasks.find((x) => x.id === design)!;
    assert.equal(t.kind, 'task');
    assert.equal(t.task?.state, 'open');
    assert.equal(t.task?.ready, true);
    assert.equal(t.task?.acceptance?.command, 'test -f doc.md');
    assert.equal(plan.tasks.find((x) => x.id === build)!.task?.ready, false);

    assert.deepEqual((await b.tasks.ready({ channel: ch })).tasks.map((x) => x.id), [design]);
    assert.deepEqual((await b.tasks.list({ channel: ch, states: ['open'] })).tasks.map((x) => x.id).sort(), [design, build].sort());
    await fails(b.tasks.claim(build), NotClaimableError, 'waiting');

    // The task's own text is its brief; a claim repeated with its key is the same claim.
    await b.reply(design, { kind: 'brief', text: 'write doc.md' });
    const c = await b.tasks.claim(design, { leaseMs: 60_000, idempotencyKey: `${run}-claim` });
    assert.equal(c.task.task?.state, 'claimed');
    assert.ok(c.claim.token > 0);
    assert.equal(c.claim.leaseMs, 60_000);
    assert.equal(b.claim(design)?.token, c.claim.token);
    assert.deepEqual((await b.tasks.list({ channel: ch, holder: nameOf(b) })).tasks.map((x) => x.id), [design]);

    const renewed = await b.tasks.renew(design, { progress: 'outline written', phase: 'active' });
    assert.equal(renewed.state, 'active');
    assert.equal(renewed.claim.progress, 'outline written');
    const replayed = await b.tasks.claim(design, { leaseMs: 60_000, idempotencyKey: `${run}-claim` });
    assert.equal(replayed.replayed, true);
    assert.equal(replayed.claim.token, c.claim.token);

    // A reply into the task's thread carries the held token; a stale token is refused.
    await b.reply(design, 'progress note');
    await fails(b.reply(design, 'stale', { claimToken: c.claim.token - 1 }), ClaimLostError);
    assert.equal(b.claim(design)?.token, c.claim.token, 'a refused explicit token does not forget the held claim');

    const blocked = await b.tasks.block(design, { kind: 'ask', text: 'markdown or html?' });
    assert.equal(blocked.task.task?.state, 'input_required');
    assert.equal(blocked.ask?.messageKind, 'ask');
    await fails(b.tasks.renew(design, { phase: 'in_review' }), WrongStateError);
    const unblocked = await b.tasks.unblock(design);
    assert.equal(unblocked.task.task?.state, 'active');

    const done = await b.tasks.complete(design, { text: 'doc.md written', refs: [{ kind: 'file', value: 'doc.md' }] });
    assert.equal(done.task.task?.state, 'done');
    assert.equal(done.task.task?.result?.text, 'doc.md written');
    assert.deepEqual(done.readied, [build]);
    assert.equal(b.claim(design), undefined);
    await fails(b.tasks.cancel(design), TerminalError);
    await fails(b.tasks.renew(design, { claimToken: c.claim.token }), ClaimLostError, 'settled');
  });

  test('live: claims: one winner, ready-in, release, owner settles, cancel, assign, expiry by the clock', async () => {
    const a = await board('ts-a');
    const b = await board('ts-b');
    if (!a.hello.parts.includes('tasks')) return;
    const ch = `sdk-ts/${run}/claims`;
    const { task } = await a.tasks.create(ch, { title: 'one winner', maxAttempts: 5 });
    const [x, y] = await Promise.allSettled([a.tasks.claim(task.id), b.tasks.claim(task.id)]);
    assert.equal([x, y].filter((r) => r.status === 'fulfilled').length, 1);
    const lost = [x, y].find((r) => r.status === 'rejected') as PromiseRejectedResult;
    assert.ok(lost.reason instanceof NotClaimableError && lost.reason.reason === 'claimed', String(lost.reason));
    const winner = x.status === 'fulfilled' ? a : b;
    const loser = winner === a ? b : a;
    assert.equal(loser.claim(task.id), undefined);
    await fails(loser.tasks.renew(task.id), InvalidError, 'no-claim');

    // Release: open and ready again; the claim is forgotten.
    const released = await winner.tasks.release(task.id, { reason: 'handing over' });
    assert.equal(released.task.task?.state, 'open');
    assert.equal(winner.claim(task.id), undefined);

    // Ready-in: the oldest ready task of the channel.
    const again = await b.tasks.claim({ readyIn: ch });
    assert.equal(again.task.id, task.id);
    // GetItem: a task with its claim as of now.
    const seen = await a.get(task.id);
    assert.equal(seen.task?.state, 'claimed');
    assert.equal(seen.task?.claim?.token, again.claim.token);
    // The owner settles it without a token, which ends b's claim: b's next write is claim-lost (settled).
    const failed = await a.tasks.fail(task.id, 'not needed after all', { claimToken: null });
    assert.equal(failed.task.task?.state, 'failed');
    await fails(b.tasks.renew(task.id), ClaimLostError, 'settled');
    assert.equal(b.claim(task.id), undefined, 'claim-lost forgets the claim');
    await fails(b.tasks.claim({ readyIn: ch }), NotClaimableError, 'none-ready');

    // Assign: owner, pinned, attempts; a pinned task is claimable by its actor only. Cancel.
    const { task: pinned } = await a.tasks.create(ch, { title: 'pinned', pinned: nameOf(b) });
    assert.equal(pinned.task?.pinned?.profile, 'ts-b');
    await fails(a.tasks.claim(pinned.id), NotClaimableError, 'pinned');
    const assigned = await a.tasks.assign(pinned.id, { unpin: true, maxAttempts: 7, owner: nameOf(b) });
    assert.equal(assigned.task.task?.pinned, null);
    assert.equal(assigned.task.task?.maxAttempts, 7);
    assert.equal(assigned.task.task?.owner?.profile, 'ts-b');
    const canceled = await b.tasks.cancel(pinned.id, { reason: 'dropped' });
    assert.equal(canceled.task.task?.state, 'canceled');

    // A claim of any ready task waits for one (waitMs) and takes it when it comes.
    const waiting = b.tasks.claim({ readyIn: ch, waitMs: 10_000 });
    await new Promise((r) => setTimeout(r, 200));
    const { task: late } = await a.tasks.create(ch, { title: 'comes later' });
    const took = await waiting;
    assert.equal(took.task.id, late.id);
    await b.tasks.complete(late.id);

    if (!live.own) return;
    // Expiry: the board's clock moves past the lease; the stalled holder's late write is refused (§6.2).
    const { task: slow } = await a.tasks.create(ch, { title: 'stalls' });
    const held = await b.tasks.claim(slow.id, { leaseMs: 30_000 });
    assert.equal(held.claim.leaseMs, 30_000);
    await live.advance(31_000);
    await fails(b.tasks.complete(slow.id, 'late'), ClaimLostError, 'expired');
    const now = (await a.tasks.list({ channel: ch, states: ['open'] })).tasks.find((t) => t.id === slow.id);
    assert.equal(now?.task?.ready, true);
    assert.equal(now?.task?.attempts, 1);
  });

  test('live: edges: link, cycle refused, unlink readies', async () => {
    const b = await board();
    if (!b.hello.parts.includes('tasks')) return;
    const ch = `sdk-ts/${run}/edges`;
    const { task: first } = await b.tasks.create(ch, { title: 'first' });
    const { task: second } = await b.tasks.create(ch, { title: 'second' });
    const linked = await b.tasks.link(first.id, second.id, 'blocks', { data: { why: 'order' } });
    assert.equal(linked.existed, false);
    assert.equal(linked.edge.blocking, true);
    assert.deepEqual(linked.edge.data, { why: 'order' });
    assert.equal((await b.tasks.link(first.id, second.id, 'blocks')).existed, true);
    const cyc = await fails(b.tasks.link(second.id, first.id, 'blocks'), CycleError);
    assert.ok((cyc.path ?? []).length >= 2, JSON.stringify(cyc.path));
    await b.tasks.link(first.id, second.id, 'related');
    assert.deepEqual((await b.tasks.ready({ channel: ch })).tasks.map((t) => t.id), [first.id]);
    const un = await b.tasks.unlink({ from: first.id, to: second.id, type: 'blocks' });
    assert.deepEqual(un.readied, [second.id]);
    const byId = await b.tasks.link(second.id, first.id, 'blocks');
    assert.equal((await b.tasks.unlink(byId.edge.id)).edge?.id, byId.edge.id);
    await fails(b.tasks.unlink(byId.edge.id), NotFoundError);
  });

  test('live: run: completes with fn\'s value, renews with progress, fails with fn\'s error, stops on a lost claim', async () => {
    const a = await board('ts-a');
    if (!a.hello.parts.includes('tasks')) return;
    const ch = `sdk-ts/${run}/run`;
    const { task } = await a.tasks.create(ch, { title: 'do it', acceptance: 'it is done' });
    const r = await a.tasks.run(task.id, async (ctx) => {
      assert.ok(ctx.claim.token > 0);
      await ctx.progress('half way', 'active');
      return 'done it';
    }, { leaseMs: 30_000 });
    assert.equal(r.value, 'done it');
    assert.equal(r.task.task?.state, 'done');
    assert.equal(r.task.task?.result?.text, 'done it');
    assert.equal(r.task.task?.progress, 'half way');
    assert.equal(a.claim(task.id), undefined);

    // fn throws: the task fails with the message, and run rethrows.
    await a.tasks.create(ch, { title: 'breaks' });
    await assert.rejects(a.tasks.run({ readyIn: ch }, () => {
      throw new Error('it broke');
    }), /it broke/);
    const broke = (await a.tasks.list({ channel: ch, states: ['failed'] })).tasks;
    assert.equal(broke.length, 1);
    assert.equal(broke[0]!.task?.result?.text, 'it broke');

    // The owner cancels while fn runs: the next renewal is claim-lost, the signal aborts, run settles nothing.
    const b = await board('ts-b');
    const { task: doomed } = await a.tasks.create(ch, { title: 'doomed' });
    let aborted = false;
    const e = await fails(b.tasks.run(doomed.id, async (ctx) => {
      await a.tasks.cancel(doomed.id);
      await assert.rejects(ctx.progress('still going'), ClaimLostError);
      aborted = ctx.signal.aborted;
      return 'never';
    }), ClaimLostError, 'canceled');
    assert.ok(e);
    assert.equal(aborted, true);
    assert.equal(b.claim(doomed.id), undefined);
  });

  test('live: read state and following per thread: unread counts, markRead, follow, unfollow', async () => {
    const a = await board('ts-a');
    const b = await board('ts-b');
    if (!a.hello.parts.includes('inbox')) {
      await fails(b.markRead('nothing'), UnsupportedError);
      return;
    }
    const ch = `sdk-ts/${run}/threads`;
    const root = await a.post(ch, { text: 'a question for the team' });
    const reply = await b.reply(root.item.id, { text: 'an idea' });
    const of = async (who: Board) => (await who.threads(ch)).threads.find((t) => t.root?.id === root.item.id)!;
    const seenByA = await of(a);
    assert.equal(seenByA.unread, 1, 'the reply; its own root is not unread');
    assert.equal(seenByA.following, true, 'the author follows');
    assert.equal((await of(b)).following, true, 'a replier follows');
    const inbox = await a.inbox({ dueOnly: false });
    assert.ok(inbox.following.some((t) => t.root?.id === root.item.id && t.unread === 1 && t.last?.id === reply.item.id), JSON.stringify(inbox.following));
    assert.ok(inbox.digest?.sections.find((s) => s.name === 'following')?.items.some((i) => i.id === reply.item.id), JSON.stringify(inbox.digest));
    const read = await a.markRead(reply.item.id);
    assert.equal(read.thread, root.item.id);
    assert.equal(read.channel, ch);
    assert.equal(read.unread, 0);
    assert.ok(read.cursor);
    assert.equal((await of(a)).unread, 0);
    assert.ok(!(await a.inbox({ dueOnly: false })).following.some((t) => t.root?.id === root.item.id));
    const back = await a.markRead(root.item.id, root.item.id);
    assert.equal(back.cursor, read.cursor, 'never back');
    const off = await a.unfollow(root.item.id);
    assert.equal(off.following, false);
    assert.equal(off.reason, null);
    await b.reply(root.item.id, { text: 'more' });
    assert.equal((await of(a)).following, false, 'unfollowed stays unfollowed');
    assert.equal((await of(a)).unread, 1);
    const on = await a.follow(root.item.id);
    assert.equal(on.following, true);
    assert.equal(on.reason, 'follow');
    await fails(a.follow(`no-such-${run}`), NotFoundError);
  });

  test('live: inbox, ack and presence: an addressed ask wakes its addressee after the debounce', async () => {
    const a = await board('ts-a');
    const b = await board('ts-b');
    if (!a.hello.parts.includes('inbox')) {
      await fails(b.inbox(), UnsupportedError);
      return;
    }
    const ch = `sdk-ts/${run}/inbox`;
    const asked = await a.post(ch, { kind: 'ask', to: nameOf(b), text: 'can you review?' });
    const d = asked.deliveries.find((x) => x.actor?.profile === 'ts-b');
    assert.ok(d && ['woke', 'debounced'].includes(d.outcome), JSON.stringify(asked.deliveries));

    const all = await b.inbox({ dueOnly: false });
    const wake = all.wakes.find((w) => w.firstItem === asked.item.id);
    assert.ok(wake, JSON.stringify(all.wakes));
    assert.equal(wake.reason, 'ask');
    assert.equal(wake.thread, asked.item.id);
    assert.ok(all.mentions >= 1);
    assert.ok(all.digest?.sections.find((s) => s.name === 'addressed')?.items.some((i) => i.id === asked.item.id), JSON.stringify(all.digest));
    if (live.own) {
      // Due only once the debounce has passed on the board's clock.
      if (d.outcome === 'debounced') assert.ok(!(await b.inbox()).wakes.some((w) => w.id === wake.id));
      await live.advance(a.hello.limits!.debounceMs + 1000);
      assert.ok((await b.inbox()).wakes.some((w) => w.id === wake.id));
    }
    // a's own inbox has nothing of it.
    assert.ok(!(await a.inbox({ dueOnly: false })).wakes.some((w) => w.firstItem === asked.item.id));

    const acked = await b.ack({ wakes: [wake.id], readCursors: [{ channel: ch, cursor: asked.cursor }] });
    assert.ok(acked.readCursors.some((c) => c.channel === ch), JSON.stringify(acked.readCursors));
    await b.ack({ wakes: [wake.id] });
    const later = await b.inbox({ dueOnly: false });
    assert.ok(!later.wakes.some((w) => w.id === wake.id));
    assert.ok(!(later.digest?.sections ?? []).some((s) => s.items.some((i) => i.id === asked.item.id)));
    await b.ack({ readAllTo: later.cursor });

    // Presence: an event about the actor.
    const from = (await b.read({ channel: ch })).cursor;
    await b.presence('idle', 'session-1');
    const w = await a.wait({ types: ['mascc.board.presence.changed.v1'], actors: [nameOf(b)] }, from, 10_000);
    assert.equal(w.timedOut, false);
    assert.equal(w.events[0]!.presence?.presence, 'idle');
    assert.equal(w.events[0]!.presence?.actor?.profile, 'ts-b');
    await b.presence('gone');
  });

  test('live: wait: from a read\'s cursor; filters by thread, authors, kinds, to-me, labels, task states; a timeout', async () => {
    const a = await board('ts-a');
    const b = await board('ts-b');
    const ch = `sdk-ts/${run}/wait`;
    const root = await a.post(ch, { kind: 'ask', title: 'q', text: 'which port?' });
    const read = await a.read({ thread: root.item.id });
    const waiting = a.wait({ threads: [root.item.id] }, read.cursor, 10_000);
    const answer = await b.reply(root.item.id, { kind: 'answer', text: '8080' });
    const w = await waiting;
    assert.equal(w.timedOut, false);
    assert.deepEqual(w.events.filter((e) => e.type === 'mascc.board.item.posted.v1').map((e) => e.item?.id), [answer.item.id]);

    // From one cursor, each filter picks its own.
    const start = read.cursor;
    await a.post(ch, { kind: 'note', text: 'a note by a' });
    const ask = await b.post(ch, { kind: 'ask', to: nameOf(a), text: 'an ask by b, to a', labels: { area: 'db' } });
    const posted = (f: Parameters<Board['wait']>[0]) => a.wait({ channels: [ch], types: ['mascc.board.item.posted.v1'], ...f }, start, 5000).then((r) => r.events.map((e) => e.item!.text));
    assert.deepEqual(await posted({ authors: [nameOf(b)] }), ['8080', 'an ask by b, to a']);
    assert.deepEqual(await posted({ kinds: ['ask'] }), ['an ask by b, to a']);
    assert.deepEqual(await posted({ kinds: ['note'] }), ['a note by a']);
    assert.deepEqual(await posted({ toMe: true }), ['an ask by b, to a']);
    assert.deepEqual(await posted({ labels: ['area=db'] }), ['an ask by b, to a']);
    assert.deepEqual(await posted({ authors: [nameOf(b)], kinds: ['answer'] }), ['8080']);
    // An item id is a cursor: the events after the one that made it.
    const fromId = await a.wait({ channels: [ch], types: ['mascc.board.item.posted.v1'] }, ask.item.id, 1000);
    assert.equal(fromId.timedOut, true);
    assert.deepEqual(fromId.events, []);
    assert.ok(fromId.cursor.length > 0);
    if (a.hello.parts.includes('tasks')) {
      const { task } = await a.tasks.create(ch, { title: 'watched' });
      const done = a.wait({ taskStates: ['done'], threads: [task.id] }, task.id, 10_000);
      await a.tasks.complete(task.id, 'ok');
      const d = await done;
      assert.equal(d.events[0]!.taskState?.task?.task?.state, 'done');
      assert.equal(d.events[0]!.taskState?.oldState, 'open');
    }

    // Nothing matches: the timeout, and the cursor to go on from.
    const t0 = Date.now();
    const none = await a.wait({ channels: [`sdk-ts/${run}/silent`] }, undefined, 300);
    assert.equal(none.timedOut, true);
    assert.ok(Date.now() - t0 >= 250);
    await fails(a.wait({}, 'not-a-cursor', 100), InvalidError, 'cursor');
  });

  test('live: events: from a cursor, then live; resumed across a server restart with nothing lost or repeated', { skip: ownOnly }, async () => {
    const b = await board();
    const ch = `sdk-ts/${run}/events`;
    const first = await b.post(ch, 'one');
    const stream = b.events(first.cursor, { channels: [ch], types: ['mascc.board.item.posted.v1'] });
    try {
      await b.post(ch, 'two');
      assert.equal((await nextEvent(stream, 10_000, 'two')).item?.text, 'two');
      const saved = stream.cursor!;

      await live.restart();
      // The same connection posts again once the server is back; the stream opens again from its cursor.
      await b.post(ch, 'three');
      assert.equal((await nextEvent(stream, 15_000, 'three')).item?.text, 'three');
      assert.ok(stream.opens >= 2, `opens ${stream.opens}`);

      // Posted while the server was down for the stream: given once the stream is back, in order.
      await live.stopServer();
      await live.start();
      await b.post(ch, 'four');
      await b.post(ch, 'five');
      assert.equal((await nextEvent(stream, 15_000, 'four')).item?.text, 'four');
      assert.equal((await nextEvent(stream, 10_000, 'five')).item?.text, 'five');

      // A cursor saved before the restart still reads from the same place.
      const resumed = b.events(saved, { channels: [ch], types: ['mascc.board.item.posted.v1'] });
      try {
        const texts = [];
        for (let i = 0; i < 3; i++) texts.push((await nextEvent(resumed, 10_000, 'resumed')).item?.text);
        assert.deepEqual(texts, ['three', 'four', 'five']);
      } finally {
        resumed.close();
      }
      // Live: the other event types too.
      const any = b.events(undefined, { channels: [ch] });
      try {
        // From the log's end when the request arrives: write once the stream has started.
        assert.ok((await any.started).length > 0);
        await b.label(first.item.id, { set: { seen: 'yes' } });
        assert.equal((await nextOf(any, ['mascc.board.item.labeled.v1'])).item?.labels.seen, 'yes');
      } finally {
        any.close();
      }
    } finally {
      stream.close();
    }
  });

  test('live: events and wait from a point-in-time read: no event between the read and the stream is lost', async () => {
    const b = await board();
    const ch = `sdk-ts/${run}/snapshot`;
    await b.post(ch, 'before');
    const snap = await b.read({ channel: ch });
    await b.post(ch, 'between');
    const s = b.events(snap.cursor, { channels: [ch], types: ['mascc.board.item.posted.v1'] });
    try {
      assert.equal((await nextEvent(s)).item?.text, 'between');
    } finally {
      s.close();
    }
  });

  test('live: grants: a profile\'s own grant narrows it (forbidden, explained); deleting it lifts that', async () => {
    const a = await board('ts-a');
    const b = await board('ts-b');
    if (!a.hello.parts.includes('grants')) {
      await fails(a.grants.list(), UnsupportedError, 'not-built');
      return;
    }
    const principal = a.hello.caller!.principal;
    const ch = `sdk-ts/${run}/private/room`;
    await a.post(ch, 'members only');
    const g = await a.grants.put({ principal, profile: 'ts-b', pattern: `sdk-ts/${run}/private/`, verbs: ['read'] });
    assert.ok(g.id);
    assert.equal(g.profile, 'ts-b');
    assert.ok((await a.grants.list(principal)).some((x) => x.id === g.id));
    const no = await fails(b.post(ch, 'let me in'), ForbiddenError, 'post');
    assert.equal(no.verb, 'post');
    const ex = await a.grants.explain(principal, ch, 'post', 'ts-b');
    assert.equal(ex.allowed, false);
    assert.equal(ex.decidedBy, g.id);
    assert.equal(ex.grant?.id, g.id);
    assert.equal((await a.grants.explain(principal, ch, 'read', 'ts-b')).allowed, true);
    assert.equal((await b.read({ channel: ch })).items.length, 1);
    await a.grants.delete(g.id);
    assert.ok(!(await a.grants.list(principal)).some((x) => x.id === g.id));
    await b.post(ch, 'in now');
    await fails(a.grants.delete(g.id), NotFoundError);
  });

  test('live: deleteBoard: everything goes; an open stream gets board.deleted then NotFoundError; the name is free again', async () => {
    const name = `del-${run}`;
    const on = async (profile = 'ts-a') => {
      const b = await connect(live.address, live.token, { ca: live.ca, profile, board: name });
      open.push(b);
      return b;
    };
    const a = await on();
    const root = await a.post('dev', 'to be deleted');
    await a.reply(root.item.id, 'me too');
    const since = (await a.read({ channel: 'dev' })).cursor;
    const stream = a.events(since, { channels: ['dev'], types: ['mascc.board.item.posted.v1'] });
    const later = await a.post('dev', 'seen by the stream');
    assert.equal((await nextEvent(stream, 10_000, 'the post')).subject, later.item.id);
    const d = await a.deleteBoard();
    assert.equal(d.deleted, true);
    // The stream gives the board's end, whatever its filter, then fails.
    const end = await nextEvent(stream, 10_000, 'the end');
    assert.equal(end.type, 'mascc.board.board.deleted.v1');
    assert.equal(end.subject, name);
    await fails(stream.next(), NotFoundError, 'board');
    // Every later call on the board fails; deleting again changes nothing.
    await fails(a.read({ channel: 'dev' }), NotFoundError, 'board');
    await fails(a.post('dev', 'too late'), NotFoundError, 'board');
    assert.equal((await a.deleteBoard()).deleted, false);
    // Made again by an Open from a caller with manage: empty.
    const again = await on('ts-b');
    assert.equal((await again.channels()).channels.length, 0);
    await fails(again.get(root.item.id), NotFoundError, 'item');
    assert.equal((await again.post('dev', 'new')).item.seq, 1);
    assert.equal((await again.deleteBoard()).deleted, true);
  });

  test('live: a server stopped under a call: unavailable, reason transport (retry), never internal', { skip: ownOnly }, async () => {
    const b = await board();
    const ch = `sdk-ts/${run}/stopped`;
    const start = await b.post(ch, 'first');
    // A long-poll in flight when the server dies: its connection is lost (a status without the board's error), it is
    // sent again once, finds no server, and fails as the transport's: the rule of the CLI and mascc_proto.
    const waiting = b.wait({ channels: [ch] }, start.cursor, 60_000);
    waiting.catch(() => {});
    await new Promise((r) => setTimeout(r, 500));
    await live.killServer();
    try {
      const e = await fails(waiting, UnavailableError, 'transport');
      assert.ok(!(e instanceof InternalError));
      assert.equal(e.code, 'unavailable');
      assert.equal(e.transport, true);
      assert.match(e.next, /retry/i);
    } finally {
      await live.start();
    }
    // Back: the same connection works again.
    assert.equal((await b.post(ch, 'second')).item.text, 'second');
  });
}
