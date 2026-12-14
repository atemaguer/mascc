// What the runtimes this SDK runs on (Node, and Bun: a product embeds it) do differently, and what was lost to it.
// `npm test` runs this file under both; the Bun-only tests are skipped under Node. The first test must stay the first
// connection of this process (each test file runs in its own process, under node --test and under test:bun).

import assert from 'node:assert/strict';
import { after, test } from 'node:test';
import { open, type Mascc } from '../src/index.js';
import { git, Sandbox } from './helpers.js';

const BUN = typeof (globalThis as { Bun?: unknown }).Bun !== 'undefined';
/** A test of Bun only: skipped under Node (Bun's node:test has no `skip` option, so decided here). */
const bunOnly = BUN ? test : test.skip;

const opened: Mascc[] = [];
const sandboxes: Sandbox[] = [];
after(async () => {
  for (const m of opened) await m.close();
  for (const sb of sandboxes) sb.cleanup();
});

test('the first connection of a process, from a test body, to a server not started yet: open starts it', async () => {
  // Under Bun 1.3.6, a connect to a Unix socket that is not there fails inside net.connect, and the first time in a
  // process, when the caller was entered from native code (a `bun test` body here; a Bun.serve handler in an
  // application), the socket's 'error' runs before net.connect returns: before grpc-js listens for it, so an uncaught
  // exception instead of a failed attempt, and no server started. The client connects from the event loop instead.
  const sb = new Sandbox();
  sandboxes.push(sb);
  const m = await open(sb.main);
  opened.push(m);
  assert.ok(m.server && m.server.pid > 0, 'it started a server');
  assert.ok((await m.revision()) >= 0);
});

bunOnly('Bun: 300 calls on one connection, the last a landing, all answered on that connection', async () => {
  // The incident (docs/changelog.md 2026-11-30, "mascc serve never drops a call silently"): grpc-js under Bun sends
  // every call with an empty HTTP/2 DATA frame that does not end the stream, and h2 ends a connection after 100 of
  // them. An embedder's relay made 100 calls on its connection in a turn; the 101st, its `commit`, lost the connection
  // and nothing landed. A read that loses its connection is sent again on a new one, so this test also checks that
  // the connection was never replaced (no `reconnect`, the same server).
  const sb = new Sandbox();
  sandboxes.push(sb);
  const m = await open(sb.main, { leaseTtl: 0 });
  opened.push(m);
  let reconnects = 0;
  m.client.on('reconnect', () => reconnects++);
  const pid = m.server!.pid;
  const wt = sb.wt('a');
  const t = await m.begin({ workspace: wt, agent: 'relay', session: 'turn-1' });
  let calls = 2; // open, begin
  sb.write(wt, 'README.md', '# demo, the 300th call lands this\n');
  git(wt, ['commit', '-qam', 'the change to land']);
  const main0 = git(sb.main, ['rev-parse', 'main']);
  while (calls < 299) {
    if (calls % 2) await t.observe({ kind: 'read', path: 'README.md', content: sb.read(wt, 'README.md') });
    else await m.revision();
    calls++;
  }
  const landed = await t.commit();
  calls++;
  assert.equal(calls, 300);
  assert.equal(landed.result, 'landed', JSON.stringify(landed));
  assert.notEqual(git(sb.main, ['rev-parse', 'main']), main0, 'main moved');
  assert.match(git(sb.main, ['show', 'main:README.md']), /300th call lands this/);
  assert.equal(reconnects, 0, 'no call needed a new connection');
  assert.equal(m.server!.pid, pid);
});
