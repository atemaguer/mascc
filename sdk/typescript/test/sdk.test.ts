// The SDK's operations against a real `mascc serve`, started by the SDK in a sandbox: two agents in two workspaces,
// invalidations (pulled and pushed), read, sync, validate, prepare, commit (landed, rejected, conflict), abort, and
// the error codes.

import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { after, test } from 'node:test';
import { MasccError, open, PolicyError, type Mascc, type Transaction, type Warning } from '../src/index.js';
import { changeFoo, git, mkdir, Sandbox, STALE_READS_INTERRUPT, until } from './helpers.js';

const opened: Mascc[] = [];
const sandboxes: Sandbox[] = [];
after(async () => {
  for (const m of opened) await m.close();
  for (const sb of sandboxes) sb.cleanup();
});

async function setup(o: ConstructorParameters<typeof Sandbox>[0] = {}, openOptions: Parameters<typeof open>[1] = {}) {
  const sb = new Sandbox(o);
  sandboxes.push(sb);
  const m = await open(sb.main, openOptions);
  opened.push(m);
  return { sb, m };
}

/** Alice in wt-a, bob in wt-b; bob read src/app.py. */
async function pair(m: Mascc, sb: Sandbox): Promise<{ alice: Transaction; bob: Transaction }> {
  const alice = await m.begin({ workspace: sb.wt('a'), agent: 'alice', session: 's-alice' });
  const bob = await m.begin({ workspace: sb.wt('b'), agent: 'bob', session: 's-bob' });
  await bob.observe({ kind: 'read', path: 'src/app.py', content: sb.read(sb.wt('b'), 'src/app.py') });
  return { alice, bob };
}

async function aliceChangesFoo(sb: Sandbox, alice: Transaction, to?: string): Promise<void> {
  const { before, after } = changeFoo(sb, sb.wt('a'), to);
  await alice.observe({ kind: 'write', path: 'src/app.py', before, after });
}

function code(e: unknown): string {
  assert.ok(e instanceof MasccError, `not a MasccError: ${String(e)}`);
  return e.code;
}

test('two agents: a write by one is an invalidation for the reader in another workspace, delivered once', async () => {
  const { sb, m } = await setup();
  const { alice, bob } = await pair(m, sb);
  assert.equal(alice.id, null, 'no transaction before the first observation');
  assert.match(alice.workspaceId, /^ws-[0-9a-f]{16}$/);
  assert.notEqual(alice.workspaceId, bob.workspaceId);
  assert.equal(alice.agent, 'alice');
  assert.equal(bob.session, 's-bob');
  assert.equal(typeof bob.id, 'number');
  const r0 = await m.revision();
  await aliceChangesFoo(sb, alice);
  assert.equal(typeof alice.id, 'number');
  assert.ok((await m.revision()) > r0, 'an observation advances the revision');
  assert.deepEqual([...(await bob.invalidations())], [], 'bob only read it: a stale read waits for the digest');
  const ws = await bob.invalidations({ digest: true });
  assert.ok(Array.isArray(ws));
  const w = ws.find((x) => x.path === 'src/app.py');
  assert.ok(w, JSON.stringify(ws));
  assert.equal(w.kind, 'stale_read');
  assert.equal(w.from.agent, 'alice');
  assert.equal(w.from.workspace, sb.wt('a'));
  assert.equal(w.symbol, 'foo');
  assert.equal(w.facet, 'signature');
  assert.equal(w.relevant, true);
  assert.ok(w.createdAt > 0);
  assert.equal(w.read?.via, 'read');
  assert.equal(ws.more, 0);
  assert.equal(typeof ws.asOf, 'number');
  assert.ok(!Object.keys(ws).includes('asOf'), 'asOf is not enumerable');
  assert.match(m.format(ws), /^\[mascc\] \d+ warnings? about parallel work in this repository:\n- \[(high|medium)\] src\/app.py: alice /);
  assert.deepEqual([...(await bob.invalidations({ digest: true }))], [], 'delivered once');
  // The default session: one per workspace.
  const anon = await m.begin({ workspace: path.join(sb.wt('a'), 'src') });
  assert.equal(anon.workspaceId, alice.workspaceId);
  assert.match(anon.session, /^[0-9a-f]{16}$/);
  assert.equal(anon.agent, null);
});

test('on("invalidate"): pushed by the server, with the transaction; off() stops it', async () => {
  const { sb, m } = await setup({}, { policy: STALE_READS_INTERRUPT });
  const { alice, bob } = await pair(m, sb);
  const got: Array<[Warning, Transaction]> = [];
  const fn = (w: Warning, t: Transaction) => got.push([w, t]);
  m.on('invalidate', fn);
  // The watch is there before the write: what comes is pushed, not found by the first look.
  assert.ok(await until(async () => (await m.status()).watches === 1));
  await aliceChangesFoo(sb, alice);
  assert.ok(await until(() => got.length > 0), 'a pushed invalidation');
  const [w, t] = got[0]!;
  assert.equal(t, bob, 'the same Transaction object begin returned');
  assert.equal(w.path, 'src/app.py');
  assert.equal(w.from.agent, 'alice');
  assert.deepEqual([...(await bob.invalidations())], [], 'the listener took them: delivered');
  const status = await m.status();
  assert.equal(status.watches, 1);
  m.off('invalidate', fn);
  assert.ok(await until(async () => (await m.status()).watches === 0), 'off() ends the watch');
  // Not listening: the next one waits for invalidations().
  const n = got.length;
  const before = sb.read(sb.wt('a'), 'src/app.py');
  const after = before.replace('def foo(a, b):', 'def foo(a, b, c):');
  sb.write(sb.wt('a'), 'src/app.py', after);
  await alice.observe({ kind: 'write', path: 'src/app.py', before, after });
  assert.ok(await until(async () => (await bob.invalidations()).length > 0));
  assert.equal(got.length, n);
});

test('workspaces: register a git-worktree workspace and get its id; list them; another kind is unsupported', async () => {
  const { sb, m } = await setup();
  const dir = sb.addWorkspace('c');
  const ws = await m.workspaces.register('git-worktree', path.join(dir, 'src'), 's-owner');
  assert.match(ws.id, /^ws-[0-9a-f]{16}$/);
  assert.equal(ws.kind, 'git-worktree');
  assert.equal(ws.locator, dir);
  assert.ok(ws.repository.length > 0);
  assert.ok(ws.machine.length > 0);
  assert.deepEqual(await m.workspaces.register('git-worktree', dir), ws, 'registering again gives the same workspace');
  const listed = await m.workspaces.list();
  assert.deepEqual(listed.find((w) => w.id === ws.id), ws, JSON.stringify(listed));
  // A workspace that a transaction began in is known too.
  const a = await m.begin({ workspace: sb.wt('a') });
  assert.ok((await m.workspaces.list()).some((w) => w.id === a.workspaceId && w.locator === sb.wt('a')));
  await assert.rejects(m.workspaces.register('sandbox', 'box-1'), (e) => code(e) === 'unsupported');
  await assert.rejects(m.workspaces.register('clone', dir), (e) => code(e) === 'not-a-workspace', 'a worktree is not a clone');
});

test('workspaces: register a clone the harness made with plain git (its origin is the shared remote)', async () => {
  const { sb, m } = await setup();
  const remote = path.join(sb.base, 'remote.git');
  git(sb.base, ['clone', '-q', '--bare', sb.main, remote]);
  const dir = path.join(sb.base, 'wt-c');
  git(sb.base, ['clone', '-q', remote, dir]);
  git(dir, ['checkout', '-q', '-b', 'c']);
  const ws = await m.workspaces.register('clone', dir);
  assert.equal(ws.kind, 'clone');
  assert.match(ws.id, /^ws-[0-9a-f]{16}$/);
  assert.equal(ws.locator, fs.realpathSync(dir));
  assert.deepEqual(await m.workspaces.register('clone', dir), ws, 'registering again gives the same workspace');
  assert.equal(git(dir, ['config', '--get', 'mascc.workspace']), ws.id);
  assert.ok(git(sb.main, ['ls-remote', remote, 'refs/mascc/wip/*']).includes(ws.id), 'its state is published');
  const t = await m.begin({ workspace: ws });
  assert.equal(t.workspaceId, ws.id);
});

test('begin: the workspace as a Workspace, as its id, or as a path inside it is the same workspace', async () => {
  const { sb, m } = await setup();
  const ws = await m.workspaces.register('git-worktree', sb.wt('a'));
  const byWorkspace = await m.begin({ workspace: ws, session: 's-1' });
  const byId = await m.begin({ workspace: ws.id, session: 's-1' });
  const byPath = await m.begin({ workspace: path.join(sb.wt('a'), 'src'), session: 's-1' });
  const cwd = process.cwd();
  process.chdir(sb.wt('a'));
  let byRelative: Transaction;
  try {
    byRelative = await m.begin({ workspace: 'src', session: 's-1' });
  } finally {
    process.chdir(cwd);
  }
  for (const t of [byWorkspace, byId, byPath, byRelative]) assert.equal(t.workspaceId, ws.id);
  // The same transaction, whichever way it was named.
  await byId.observe({ kind: 'read', path: 'src/app.py', content: sb.read(sb.wt('a'), 'src/app.py') });
  assert.equal(typeof byId.id, 'number');
  assert.equal((await byPath.lease())?.state, 'active');
  // An id the store doesn't know, and a path in no workspace.
  await assert.rejects(m.begin({ workspace: 'ws-0000000000000000' }), (e) => code(e) === 'not-a-workspace');
  await assert.rejects(m.begin({ workspace: sb.base }), (e) => code(e) === 'not-a-workspace');
});

test('read: other transactions\' uncommitted changes; unsupported isolation; uncommitted-off', async () => {
  const { sb, m } = await setup();
  const { alice, bob } = await pair(m, sb);
  await aliceChangesFoo(sb, alice);
  const r = await bob.read('src/app.py', { isolation: 'read-uncommitted' });
  assert.equal(r.target, 'src/app.py');
  assert.equal(r.kind, 'path');
  assert.equal(r.peers.length, 1, JSON.stringify(r));
  assert.equal(r.peers[0]!.work.workspace, sb.wt('a'));
  assert.equal(r.peers[0]!.state, 'uncommitted');
  assert.match(r.peers[0]!.text ?? '', /def foo\(a, b\):/);
  assert.match(r.text, /def foo\(a, b\)/);
  const sym = await bob.read('foo');
  assert.equal(sym.kind, 'symbol');
  await assert.rejects(bob.read('foo', { isolation: 'serializable' }), (e) => code(e) === 'unsupported');

  const off = await setup({ policy: { version: 1, warn: { uncommitted: false } } });
  const p = await pair(off.m, off.sb);
  await assert.rejects(p.bob.read('src/app.py'), (e) => code(e) === 'uncommitted-off');
});

test('sync: merges what landed on the target into the workspace', async () => {
  const { sb, m } = await setup();
  const { alice, bob } = await pair(m, sb);
  await aliceChangesFoo(sb, alice, 'def foo(a, b=0):');
  git(sb.wt('a'), ['commit', '-qam', 'foo takes b']);
  const landed = await alice.commit();
  assert.equal(landed.result, 'landed', JSON.stringify(landed));
  const s = await bob.sync();
  assert.equal(s.result, 'merged', JSON.stringify(s));
  if (s.result === 'merged') {
    assert.equal(s.target, 'main');
    assert.deepEqual(s.files, ['src/app.py']);
    assert.equal(typeof s.text, 'string');
  }
  assert.match(sb.read(sb.wt('b'), 'src/app.py'), /def foo\(a, b=0\):/);
  const again = await bob.sync();
  assert.equal(again.result, 'skipped');
  if (again.result === 'skipped') assert.equal(again.reason, 'no_change');
});

test('validate, then commit: landed, then rejected with findings', async () => {
  const { sb, m } = await setup();
  const { alice, bob } = await pair(m, sb);
  // bob writes code that calls foo; alice changes foo's signature.
  const before = sb.read(sb.wt('b'), 'src/app.py');
  const after = before + '\n\ndef baz():\n    return foo(2)\n';
  sb.write(sb.wt('b'), 'src/app.py', after);
  await bob.observe({ kind: 'write', path: 'src/app.py', before, after });
  git(sb.wt('b'), ['commit', '-qam', 'baz']);
  // alice changes foo's parameters, and its caller bar in the same file.
  const aBefore = sb.read(sb.wt('a'), 'src/app.py');
  const aAfter = aBefore.replace('def foo(a):', 'def foo(a, b):').replace('return foo(1)', 'return foo(1, 0)');
  sb.write(sb.wt('a'), 'src/app.py', aAfter);
  await alice.observe({ kind: 'write', path: 'src/app.py', before: aBefore, after: aAfter });
  git(sb.wt('a'), ['commit', '-qam', 'foo takes b']);
  assert.deepEqual(await alice.validate(), []);
  const live = await bob.validate({ live: true });
  assert.ok(Array.isArray(live));
  const landed = await alice.commit();
  assert.equal(landed.result, 'landed');
  assert.equal(landed.target, 'main');
  assert.equal(landed.attempts, 1);
  assert.equal(typeof landed.txnId, 'number');
  assert.equal(landed.alreadyLanded, undefined);
  // Asked for again (its answer lost, or another caller): that landing is the answer, nothing lands twice.
  const again = await alice.commit();
  assert.equal(again.result, 'landed');
  assert.equal(again.txnId, landed.txnId);
  assert.deepEqual(again.alreadyLanded, { by: 'commit()', at: again.alreadyLanded!.at, commit: landed.candidate });
  assert.equal(typeof again.alreadyLanded!.at, 'number');
  assert.match(again.summary, /^The changes were already in main: commit\(\) landed them\.$/);
  const findings = await bob.validate();
  assert.ok(findings.length > 0, 'bob calls the old foo');
  assert.ok(!('callIds' in findings[0]!), 'findings are cleaned of store ids');
  const dry = await bob.commit({ dryRun: true });
  assert.equal(dry.result, 'rejected');
  const rejected = await bob.commit();
  assert.equal(rejected.result, 'rejected', JSON.stringify(rejected));
  assert.ok(rejected.blocking.some((f) => f.path === 'src/app.py'), JSON.stringify(rejected.blocking));
  assert.match(rejected.reason ?? '', /blocking finding/);
  // The summary: one sentence about the main finding, for a person.
  assert.match(rejected.summary, /^The changes were not landed in main: src\/app\.py: [^\n]+\.$/, rejected.summary);
});

test('prepare, then commit with expect: conflict when the target moved, landed with the current values', async () => {
  const { sb, m } = await setup();
  const { alice } = await pair(m, sb);
  await aliceChangesFoo(sb, alice, 'def foo(a, b=0):');
  git(sb.wt('a'), ['commit', '-qam', 'foo takes b']);
  const tip = git(sb.main, ['rev-parse', 'main']);
  const p = await alice.prepare();
  assert.equal(p.prepared, true, JSON.stringify(p));
  assert.equal(p.summary, 'The changes are ready to land in main (validated; its checks run when it lands).');
  assert.equal(p.base, tip);
  assert.equal(p.target, 'main');
  assert.equal(typeof p.txnId, 'number');
  assert.equal(typeof p.revision, 'number');
  assert.deepEqual(p.blocking, []);
  // main moves: the commit expecting the prepared tip is a conflict, with the current values; nothing landed.
  sb.write(sb.main, 'README.md', '# demo, moved\n');
  git(sb.main, ['commit', '-qam', 'move main']);
  const moved = git(sb.main, ['rev-parse', 'main']);
  const e = await alice.commit({ expect: { targetTip: p.base!, revision: p.revision } }).then(() => null, (x: unknown) => x);
  assert.equal(code(e), 'conflict');
  const err = e as MasccError;
  assert.equal(err.targetTip, moved);
  assert.equal(err.target, 'main');
  assert.equal(typeof err.revision, 'number');
  assert.equal(git(sb.main, ['rev-parse', 'main']), moved);
  // A stale revision only.
  await assert.rejects(alice.commit({ expect: { targetTip: moved, revision: 1 } }), (x) => code(x) === 'conflict');
  // The current values: it lands, in one attempt.
  const landed = await alice.commit({ expect: { targetTip: moved, revision: await m.revision() } });
  assert.equal(landed.result, 'landed', JSON.stringify(landed));
  assert.equal(landed.attempts, 1);
  assert.equal(landed.validatedAt[0], moved);
});

test('abort: released, readers warned; the workspace then has no transaction', async () => {
  const { sb, m } = await setup();
  const { alice, bob } = await pair(m, sb);
  await aliceChangesFoo(sb, alice);
  const a = await alice.abort({ reason: 'test' });
  assert.equal(typeof a.txnId, 'number');
  assert.equal(typeof a.released, 'boolean');
  assert.ok(Array.isArray(a.readersWarned));
  await assert.rejects(alice.abort(), (e) => code(e) === 'no-transaction');
  await assert.rejects(alice.commit(), (e) => code(e) === 'no-transaction');
  await assert.rejects(alice.prepare(), (e) => code(e) === 'no-transaction');
  // The old spelling of redo.
  const b = await bob.abort({ release: false });
  assert.equal(b.released, false);
});

test('error codes: not-a-repository, not-enabled, not-a-workspace, policy, closed', async () => {
  const sb = new Sandbox({ setup: false });
  sandboxes.push(sb);
  const notRepo = path.join(sb.base, 'not-a-repo');
  mkdir(notRepo);
  await assert.rejects(open(notRepo), (e) => code(e) === 'not-a-repository');
  await assert.rejects(open(path.join(sb.base, 'missing')), (e) => code(e) === 'not-a-repository');
  await assert.rejects(open(sb.main, { create: false }), (e) => code(e) === 'not-enabled');
  // create (the default) enables it.
  const m = await open(sb.main);
  opened.push(m);
  assert.ok(fs.existsSync(path.join(sb.stateDir(), 'state.db')));
  await assert.rejects(m.begin({ workspace: notRepo }), (e) => code(e) === 'not-a-workspace');
  await assert.rejects(open(sb.main, { policy: { warn: { enabled: 'yes' } } }), (e) => e instanceof PolicyError && code(e) === 'policy');
  const t = await m.begin({ workspace: sb.wt('a') });
  await m.close();
  await m.close(); // twice is fine
  await assert.rejects(m.revision(), (e) => code(e) === 'closed');
  await assert.rejects(t.observe({ kind: 'read', path: 'README.md' }), (e) => code(e) === 'closed');
  await assert.rejects(m.begin({ workspace: sb.wt('a') }), (e) => code(e) === 'closed');
  await assert.rejects(t.lease(), (e) => code(e) === 'closed');
});

test('a policy object is used for the connection: warn.enabled false means no invalidations', async () => {
  const { sb, m } = await setup({}, { policy: { warn: { enabled: false } } });
  const { alice, bob } = await pair(m, sb);
  await aliceChangesFoo(sb, alice);
  assert.deepEqual([...(await bob.invalidations())], []);
});
