// Finding and starting `mascc serve`: auto-start, a server another client started being reused, two clients starting
// one at the same time, autoStart off, reconnecting after the server is killed or exits (leases granted again, the
// watch re-established), and the server's leases (kept alive, revoked at close, expiry: expired and still landable).

import assert from 'node:assert/strict';
import { spawn, type ChildProcess } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { after, test } from 'node:test';
import { fileURLToPath } from 'node:url';
import { MasccError, open, type Mascc, type Transaction, type Warning } from '../src/index.js';
import { alive, changeFoo, git, Sandbox, sleep, STALE_READS_INTERRUPT, until } from './helpers.js';

const opened: Mascc[] = [];
const sandboxes: Sandbox[] = [];
const children: ChildProcess[] = [];
after(async () => {
  for (const m of opened) await m.close();
  for (const c of children) c.kill();
  for (const sb of sandboxes) sb.cleanup();
});

function sandbox(): Sandbox {
  const sb = new Sandbox();
  sandboxes.push(sb);
  return sb;
}

async function opn(dir: string, o: Parameters<typeof open>[1] = {}): Promise<Mascc> {
  const m = await open(dir, o);
  opened.push(m);
  return m;
}

function code(e: unknown): string {
  assert.ok(e instanceof MasccError, `not a MasccError: ${String(e)}`);
  return e.code;
}

/** Another client process: it opens the repository (starting a server if none answers) and stays until killed. */
async function otherClient(dir: string): Promise<{ child: ChildProcess; pid: number }> {
  const script = path.join(path.dirname(fileURLToPath(import.meta.url)), 'fixtures', 'other-client.js');
  const child = spawn(process.execPath, [script, dir], { env: process.env, stdio: ['pipe', 'pipe', 'inherit'] });
  children.push(child);
  const line = await new Promise<string>((resolve, reject) => {
    let out = '';
    child.stdout!.on('data', (d: Buffer) => {
      out += d.toString();
      if (out.includes('\n')) resolve(out.split('\n')[0]!);
    });
    child.on('exit', (c) => reject(new Error(`the other client exited (${c})`)));
  });
  return { child, pid: (JSON.parse(line) as { pid: number }).pid };
}

test('open starts a server when none answers; it runs in the repository, bound to this process', async () => {
  const sb = sandbox();
  assert.ok(!fs.existsSync(sb.socket()));
  const m = await opn(sb.main);
  const pid = m.server!.pid;
  assert.ok(pid > 0 && pid !== process.pid);
  assert.ok(alive(pid));
  assert.ok(fs.existsSync(sb.socket()));
  assert.match(m.server!.server, /^mascc\//);
  assert.equal(fs.realpathSync(m.server!.store), fs.realpathSync(path.join(sb.stateDir(), 'state.db')));
  // A second open in this process uses the same server.
  const m2 = await opn(sb.wt('a'));
  assert.equal(m2.server!.pid, pid);
  // `connections` and `grpcConnections` both count the open connections on the socket (spec/grpc.md, Status).
  const st = await m.status();
  assert.equal(st.connections, 2);
  assert.equal(st.grpcConnections, 2, 'two clients');
  assert.ok(st.grpcCalls >= 3, `two Opens and a Status: ${st.grpcCalls}`);
  await m2.close();
});

test('a server started by another client is reused; when that client exits, its server exits and this one starts its own', async () => {
  const sb = sandbox();
  const other = await otherClient(sb.main);
  const m = await opn(sb.main, { autoStart: false });
  assert.equal(m.server!.pid, other.pid, 'the other client\'s server');
  const t = await m.begin({ workspace: sb.wt('a'), session: 's-a' });
  await t.observe({ kind: 'read', path: 'README.md' });
  // The other client goes: its server (--exit-with) follows. A read-only call with autoStart off fails clearly.
  other.child.kill('SIGKILL');
  assert.ok(await until(() => !alive(other.pid), 5000), 'the server exits with the process it was started with');
  await assert.rejects(m.revision(), (e) => code(e) === 'connection');
  // With autoStart (the default), the next call starts a server for this process.
  const m2 = await opn(sb.main);
  assert.notEqual(m2.server!.pid, other.pid);
  assert.ok(alive(m2.server!.pid));
});

test('two clients starting a server at the same time end on one server', async () => {
  const sb = sandbox();
  const [a, b] = await Promise.all([otherClient(sb.main), otherClient(sb.main)]);
  assert.equal(a.pid, b.pid);
  const m = await opn(sb.main, { autoStart: false });
  assert.equal(m.server!.pid, a.pid);
});

test('autoStart off: no server answers, open fails with code connection', async () => {
  const sb = sandbox();
  await assert.rejects(open(sb.main, { autoStart: false }), (e) => code(e) === 'connection' && /autoStart is off/.test((e as Error).message));
  assert.ok(!fs.existsSync(sb.socket()), 'nothing was started');
  // A missing mascc program.
  await assert.rejects(open(sb.main, { mascc: path.join(sb.base, 'no-such-mascc') }), (e) => code(e) === 'connection' && /not found/.test((e as Error).message));
});

test('reconnect after the server is killed: a new server, leases granted again, the watch from where it was', async () => {
  const sb = sandbox();
  const m = await opn(sb.main, { policy: STALE_READS_INTERRUPT });
  const alice = await m.begin({ workspace: sb.wt('a'), agent: 'alice', session: 's-alice' });
  const bob = await m.begin({ workspace: sb.wt('b'), agent: 'bob', session: 's-bob' });
  await bob.observe({ kind: 'read', path: 'src/app.py', content: sb.read(sb.wt('b'), 'src/app.py') });
  const got: Array<[Warning, Transaction]> = [];
  m.on('invalidate', (w, t) => got.push([w, t]));
  const errors: unknown[] = [];
  m.on('error', (e) => errors.push(e));
  assert.ok(await until(async () => (await m.status()).watches === 1));
  const first = m.server!.pid;
  const leases = new Map(m.sessionLeases);
  assert.deepEqual([...leases.keys()].sort(), ['s-alice', 's-bob']);

  process.kill(first, 'SIGKILL');
  assert.ok(await until(() => !alive(first)));
  // It reconnects by itself (it has a watch and leases), starting a server for this process.
  assert.ok(await until(() => m.server !== null && m.server.pid !== first, 8000), 'a new server');
  const st = await m.status();
  assert.deepEqual(st.leases.map((l) => l.session).sort(), ['s-alice', 's-bob'], 'leases granted again on the new server');
  assert.equal(st.watches, 1, 'the watch re-established');
  // A write after the restart is pushed to bob through the new watch.
  const { before, after } = changeFoo(sb, sb.wt('a'));
  await alice.observe({ kind: 'write', path: 'src/app.py', before, after });
  assert.ok(await until(() => got.length > 0), 'pushed after the reconnect');
  assert.equal(got[0]![1], bob);
  assert.equal(got[0]![0].path, 'src/app.py');
  // The old handles were replaced: the transactions keep working.
  assert.equal((await alice.lease())?.state, 'active');
  assert.deepEqual(errors, []);
});

test('a read-only call after the server is gone reconnects; a write sent before it is gone fails only if it was in flight', async () => {
  const sb = sandbox();
  const m = await opn(sb.main, { leaseTtl: 0 });
  const t = await m.begin({ workspace: sb.wt('a') });
  const first = m.server!.pid;
  process.kill(first, 'SIGKILL');
  assert.ok(await until(() => !alive(first)));
  // Gone for this client too: it saw its connection close. A killed process stops being one `kill(pid, 0)` finds
  // before the system has closed its sockets (under load, a while before), and a call written to the connection
  // until then was sent, as far as anyone can tell: a write is not sent again (the commit below).
  assert.ok(await until(() => m.client.current() === null, 30_000), 'the client saw its connection go');
  // Nothing in flight: the next call (a write) connects again, starting a server, and is sent once.
  const r = await t.observe({ kind: 'read', path: 'README.md' });
  assert.equal(typeof r.txn, 'number');
  assert.notEqual(m.server!.pid, first);
  assert.equal(typeof (await m.revision()), 'number');
  // A commit in flight when the server dies: sent once more, to the next server (a landing asked for again answers
  // the one done, spec/sdk.md "Landing work twice").
  git(sb.wt('a'), ['commit', '-q', '--allow-empty', '-m', 'x']);
  const second = m.server!.pid;
  const pending = t.commit({ dryRun: true });
  setImmediate(() => process.kill(second, 'SIGKILL'));
  const out = await pending.then(
    (v) => ({ ok: true as const, v }),
    (e: unknown) => ({ ok: false as const, e }),
  );
  // It was answered (before the kill, or by the next server); a second loss would be a connection error.
  if (!out.ok) {
    assert.equal(code(out.e), 'connection');
    assert.match((out.e as Error).message, /sent again/);
  }
});

test('leases: granted at begin and kept alive; revoked at close; an expired transaction is still landable', async () => {
  const sb = sandbox();
  const m = await opn(sb.main, { leaseTtl: 0.6 });
  const alice = await m.begin({ workspace: sb.wt('a'), agent: 'alice', session: 's-alice' });
  const { before, after } = changeFoo(sb, sb.wt('a'), 'def foo(a, b=0):');
  await alice.observe({ kind: 'write', path: 'src/app.py', before, after });
  git(sb.wt('a'), ['commit', '-qam', 'foo takes b']);
  const lease = m.sessionLeases.get('s-alice')!;
  assert.equal(lease.ttl, 0.6);
  await sleep(1500); // more than twice the TTL: kept alive by this client
  const st = await m.status();
  assert.deepEqual(st.leases.map((l) => l.lease), [lease.lease]);
  assert.equal((await alice.lease())?.state, 'active');

  // Another client sees the lease; this one closes: its lease is revoked, the transaction expires (not aborted).
  const watcher = await opn(sb.main, { leaseTtl: 0 });
  await m.close();
  assert.deepEqual((await watcher.status()).leases, []);
  const again = await watcher.begin({ workspace: sb.wt('a'), session: 's-alice' });
  const l = await again.lease();
  assert.equal(l?.state, 'expired');
  // Still landable.
  const landed = await again.commit();
  assert.equal(landed.result, 'landed', JSON.stringify(landed));
});

test('leases: a lease not kept alive expires its session\'s transaction; activity makes it active again', async () => {
  const sb = sandbox();
  const m = await opn(sb.main, { leaseTtl: 0 });
  const t = await m.begin({ workspace: sb.wt('a'), session: 's-manual' });
  await t.observe({ kind: 'read', path: 'README.md' });
  await assert.rejects(m.leaseKeepalive(999999), (e) => code(e) === 'lease-expired');
  await assert.rejects(m.leaseGrant('s-manual', -1), (e) => code(e) === 'invalid');
  const g = await m.leaseGrant('s-manual', 0.3);
  assert.equal(g.session, 's-manual');
  assert.equal(g.ttl, 0.3);
  const k = await m.leaseKeepalive(g.lease);
  assert.equal(k.lease, g.lease);
  assert.ok(await until(async () => (await t.lease())?.state === 'expired', 5000), 'expired with its lease');
  await assert.rejects(m.leaseKeepalive(g.lease), (e) => code(e) === 'lease-expired');
  await t.observe({ kind: 'read', path: 'README.md' });
  assert.equal((await t.lease())?.state, 'active');
  const g2 = await m.leaseGrant('s-manual');
  const rv = await m.leaseRevoke(g2.lease);
  assert.deepEqual(rv.expired, [t.id]);
  assert.equal((await t.lease())?.state, 'expired');
});

test('leases: only work renews a session\'s lease; calls that only look (invalidations, lease, validate, status) do not', async () => {
  // Checked by the server's status (each lease's seconds left), not by waiting for a lease to run out, so machine load
  // can't change the result: the leases are long (an hour), and only lower bounds on elapsed time are used.
  const sb = sandbox();
  const m = await opn(sb.main, { leaseTtl: 0 });
  const looker = await m.begin({ workspace: sb.wt('a'), session: 's-look' });
  const worker = await m.begin({ workspace: sb.wt('b'), session: 's-work' });
  await looker.observe({ kind: 'read', path: 'README.md' });
  await worker.observe({ kind: 'read', path: 'README.md' });
  const look = await m.leaseGrant('s-look', 3600);
  const work = await m.leaseGrant('s-work', 3600);
  await sleep(300); // both leases are now at least 0.3 s older than their grant
  await worker.observe({ kind: 'read', path: 'README.md' }); // work: renews s-work's lease
  for (let i = 0; i < 3; i++) {
    // Looking, after the work: had any of these renewed s-look's lease, it would now have more time left than s-work's.
    await looker.invalidations();
    await looker.lease();
    await looker.validate();
    await m.status();
  }
  const leases = (await m.status()).leases;
  const left = (id: number) => {
    const l = leases.find((x) => x.lease === id);
    assert.ok(l, `lease ${id} is alive`);
    return l.left;
  };
  // s-look's lease expires at its grant + 1 h; s-work's at the observe + 1 h, at least 0.3 s later.
  assert.ok(left(work.lease) - left(look.lease) >= 0.29, `observing renews, looking does not: work ${left(work.lease)} s, look ${left(look.lease)} s left`);
  assert.ok(left(look.lease) <= 3600 - 0.29, 'looking does not keep a lease alive');
  // A keepalive is what renews it; a revoked lease is gone.
  const kept = await m.leaseKeepalive(look.lease);
  assert.equal(kept.lease, look.lease);
  await m.leaseRevoke(look.lease);
  await assert.rejects(m.leaseKeepalive(look.lease), (e) => code(e) === 'lease-expired');
});

test('a server restart needs no new begin: the transaction goes on with the handle it had', async () => {
  const sb = sandbox();
  const m = await opn(sb.main, { leaseTtl: 0 });
  const t = await m.begin({ workspace: sb.wt('a'), session: 's-a' });
  await t.observe({ kind: 'read', path: 'README.md' });
  const id = t.id;
  const first = m.server!.pid;
  process.kill(first, 'SIGKILL');
  assert.ok(await until(() => !alive(first)));
  const calls = (await m.status()).grpcCalls; // a new server, started for this call
  assert.notEqual(m.server!.pid, first);
  await t.observe({ kind: 'read', path: 'src/app.py' });
  assert.equal(t.id, id, 'the same open transaction');
  assert.equal((await t.lease())?.state, 'active');
  // Two calls since (observe, lease) and this status: no Begin was sent again.
  assert.equal((await m.status()).grpcCalls, calls + 3);
});
