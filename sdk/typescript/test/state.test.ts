// Work state (spec/grpc.md "State"): m.state() after alice's work landed shows bob behind, with the
// landing each commit came from; m.on('state', fn) hears bob's state event (an opt-in kind), m.on('target-moved', fn)
// the move with the landing's sentence; a bad level is refused.

import { readFileSync } from 'node:fs';
import { StateResponse } from '../src/gen/mascc/v1/mascc.js';
import assert from 'node:assert/strict';
import { after, test } from 'node:test';
import { MasccError, open, type Mascc, type MasccEvent, type WorkState } from '../src/index.js';
import { changeFoo, git, Sandbox, until } from './helpers.js';

const opened: Mascc[] = [];
const sandboxes: Sandbox[] = [];
after(async () => {
  for (const m of opened) await m.close();
  for (const sb of sandboxes) sb.cleanup();
});

test("state(): bob behind after alice's work landed, with the landing's sentence; on('state') hears it", async () => {
  const sb = new Sandbox();
  sandboxes.push(sb);
  const m = await open(sb.main);
  opened.push(m);
  const alice = await m.begin({ workspace: sb.wt('a'), agent: 'alice' });
  const bob = await m.begin({ workspace: sb.wt('b'), agent: 'bob' });
  await bob.observe({ kind: 'read', path: 'README.md', content: sb.read(sb.wt('b'), 'README.md') });
  const heard: MasccEvent[] = [];
  m.on('state', (e) => heard.push(e));
  const moves: MasccEvent[] = [];
  m.on('target-moved', (e) => moves.push(e));
  // An events() subscription that names no kinds gets no state events (they are opt-in).
  const all = m.events({ coalesceMs: 0 });
  const kindsSeen: string[] = [];
  void (async () => {
    for await (const e of all) kindsSeen.push(e.kind);
  })();

  const before = await m.state({ work: 'b' });
  assert.equal(before.length, 1, JSON.stringify(before));
  assert.equal(before[0]!.level, 'inner');
  assert.equal((before[0]!.work as { agent: string | null }).agent, 'bob');
  assert.equal(before[0]!.behind?.count, 0, JSON.stringify(before));

  const { before: b, after: a } = changeFoo(sb, sb.wt('a'), 'def foo(a, b=0):');
  await alice.observe({ kind: 'write', path: 'src/app.py', before: b, after: a });
  git(sb.wt('a'), ['commit', '-qam', 'foo takes b']);
  const r = await alice.commit();
  assert.equal(r.result, 'landed', JSON.stringify(r));

  const [s] = await m.state({ work: 'b' });
  assert.ok(s, 'a state of bob');
  assert.ok(s.behind && s.behind.count >= 1, JSON.stringify(s));
  assert.equal(s.behind.commits[0]?.landing?.sentence, 'The changes landed in main.', JSON.stringify(s));
  assert.equal(s.target, 'main');

  // Every open work, without naming one: alice's landed, bob's is open.
  const open_ = await m.state();
  assert.deepEqual(open_.map((x: WorkState) => (x.work as { agent: string | null }).agent), ['bob'], JSON.stringify(open_));

  await assert.rejects(m.state({ level: 'sideways' as never }), (e: unknown) => e instanceof MasccError && e.code === 'invalid');

  const bobs = () => heard.find((e) => e.work?.agent === 'bob' && ((e.state as WorkState).behind?.count ?? 0) >= 1);
  assert.ok(await until(() => Boolean(bobs()), 10000), `bob's state event after alice's landing: ${JSON.stringify(heard)}`);
  const e = bobs()!;
  assert.equal(e.kind, 'state');
  assert.equal((e.state as WorkState).level, 'inner');
  assert.ok(await until(() => kindsSeen.includes('landed'), 5000), JSON.stringify(kindsSeen));
  assert.ok(!kindsSeen.includes('state'), `a subscription with no kinds gets no state events: ${JSON.stringify(kindsSeen)}`);
  // The target moved: one target-moved event, with the landing's sentence (opt-in too).
  assert.ok(await until(() => moves.length > 0, 10000), 'a target-moved event after alice\'s landing');
  assert.equal(moves[0]!.work, null);
  assert.equal(moves[0]!.target, 'main');
  assert.equal(moves[0]!.to, git(sb.main, ['rev-parse', 'main']));
  assert.equal(moves[0]!.sentence, 'The changes landed in main.');
  assert.ok(!kindsSeen.includes('target-moved'), JSON.stringify(kindsSeen));
  all.close();
});

test('state preserves an older revision and future fields', () => {
  const fixture = new URL('../../../../crates/conformance/fixtures/state-forward.json', import.meta.url);
  const bytes = StateResponse.encode({ header: undefined, states: [JSON.parse(readFileSync(fixture, 'utf8'))] }).finish();
  const [row] = StateResponse.decode(bytes).states as WorkState[];
  assert.equal(row.asOf.revision, 7);
  assert.equal(row.behind, null);
  assert.ok('txn' in row.work && row.work.txn === null);
  assert.deepEqual(row.private, ['ahead', 'fits']);
  assert.equal(row.landing.status, 'future-status');
  assert.equal(row.landing.futureDetail, true);
  assert.equal(row.futureField, 'preserved');
});
