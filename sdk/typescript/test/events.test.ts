// The event stream (spec/grpc.md "Events", spec/sdk.md "Events"): m.events() as an async iterator (replay from a
// revision, then live, in order), m.on('landed', fn), an unknown kind refused.

import assert from 'node:assert/strict';
import fs from 'node:fs';
import path from 'node:path';
import { after, test } from 'node:test';
import { MasccError, open, type Mascc, type MasccEvent } from '../src/index.js';
import { changeFoo, git, Sandbox } from './helpers.js';

const opened: Mascc[] = [];
const sandboxes: Sandbox[] = [];
after(async () => {
  for (const m of opened) await m.close();
  for (const sb of sandboxes) sb.cleanup();
});

async function setup(): Promise<{ sb: Sandbox; m: Mascc }> {
  const sb = new Sandbox();
  sandboxes.push(sb);
  const m = await open(sb.main);
  opened.push(m);
  return { sb, m };
}

/** The next `n` events of an iterator, or fewer if `ms` passed. */
async function take(it: AsyncIterator<MasccEvent>, n: number, ms = 10000): Promise<MasccEvent[]> {
  const out: MasccEvent[] = [];
  const end = Date.now() + ms;
  while (out.length < n) {
    const left = end - Date.now();
    if (left <= 0) break;
    let timer: NodeJS.Timeout | undefined;
    const r = await Promise.race([it.next(), new Promise<null>((res) => (timer = setTimeout(() => res(null), left)))]);
    clearTimeout(timer);
    if (!r || r.done) break;
    out.push(r.value);
  }
  return out;
}

test('events(): two works in revision order, replayed from a revision, then live', async () => {
  const { sb, m } = await setup();
  const alice = await m.begin({ workspace: sb.wt('a'), agent: 'alice', session: 's-alice' });
  const bob = await m.begin({ workspace: sb.wt('b'), agent: 'bob', session: 's-bob' });
  await bob.observe({ kind: 'read', path: 'src/app.py', content: sb.read(sb.wt('b'), 'src/app.py') });
  const mid = await m.revision();
  const { before, after } = changeFoo(sb, sb.wt('a'));
  await alice.observe({ kind: 'write', path: 'src/app.py', before, after });

  const all = await take(m.events({ since: 0, coalesceMs: 0 }), 4);
  assert.deepEqual(all.map((e) => [e.kind, e.work?.agent]), [['begun', 'bob'], ['read', 'bob'], ['begun', 'alice'], ['wrote', 'alice']]);
  assert.ok(all.every((e, i) => i === 0 || all[i - 1]!.revision <= e.revision), 'in revision order');
  const wrote = all.find((e) => e.kind === 'wrote')!;
  assert.equal(wrote.work?.session, 's-alice');
  assert.deepEqual((wrote.files as Array<{ path: string }>).map((f) => f.path), ['src/app.py']);

  const stream = m.events({ since: mid, kinds: ['wrote', 'read'] });
  const replay = await take(stream, 1);
  assert.equal(replay[0]?.kind, 'wrote', JSON.stringify(replay));
  assert.ok(replay.every((e) => e.revision > mid));
  // Live: bob reads again.
  await bob.observe({ kind: 'read', path: 'README.md', content: sb.read(sb.wt('b'), 'README.md') });
  const live = await take(stream, 1);
  assert.equal(live[0]?.kind, 'read');
  assert.equal(stream.revision, live[0]!.revision, 'where to resume');
  await stream.return();
});

test("on('landed'): a landing's outcome, with its summary sentence", async () => {
  const { sb, m } = await setup();
  const got: MasccEvent[] = [];
  m.on('landed', (e) => got.push(e));
  m.on('landing', (e) => got.push(e));
  const alice = await m.begin({ workspace: sb.wt('a'), agent: 'alice' });
  const { before, after } = changeFoo(sb, sb.wt('a'), 'def foo(a, b=0):');
  await alice.observe({ kind: 'write', path: 'src/app.py', before, after });
  git(sb.wt('a'), ['commit', '-qam', 'foo takes b']);
  const r = await alice.commit();
  assert.equal(r.result, 'landed', JSON.stringify(r));
  const end = Date.now() + 10000;
  while (got.length < 2 && Date.now() < end) await new Promise((res) => setTimeout(res, 20));
  assert.deepEqual(got.map((e) => e.kind), ['landing', 'landed']);
  assert.equal(got[1]!.summary, r.summary);
  assert.deepEqual(got[1]!.files, ['src/app.py']);
});

test("events({ also }): every default kind and the opt-in one, whatever the default kinds are", async () => {
  const { sb, m } = await setup();
  const alice = await m.begin({ workspace: sb.wt('a'), agent: 'alice' });
  const { before, after } = changeFoo(sb, sb.wt('a'), 'def foo(a, b=0):');
  await alice.observe({ kind: 'write', path: 'src/app.py', before, after });
  git(sb.wt('a'), ['commit', '-qam', 'foo takes b']);
  assert.equal((await alice.commit()).result, 'landed');
  const key = (es: MasccEvent[]) => es.map((e) => `${e.revision} ${e.kind}`);
  // The stream that names no kinds is the measure: the test lists no default kind.
  const plain = await take(m.events({ since: 0, coalesceMs: 0 }), 1000, 1500);
  const more = await take(m.events({ since: 0, coalesceMs: 0, also: ['state'] }), 1000, 1500);
  assert.ok(new Set(plain.map((e) => e.kind)).size >= 3 && !plain.some((e) => e.kind === 'state'), JSON.stringify(key(plain)));
  assert.ok(more.some((e) => e.kind === 'state'), JSON.stringify(key(more)));
  assert.deepEqual(key(more.filter((e) => e.kind !== 'state')), key(plain));
  const bad = m.events({ also: ['exploded' as never] });
  await assert.rejects(() => bad.next(), (e: unknown) => e instanceof MasccError && e.code === 'invalid');
});

test('events(): an unknown kind is refused with code invalid', async () => {
  const { m } = await setup();
  const it = m.events({ kinds: ['exploded' as never] });
  await assert.rejects(() => it.next(), (e: unknown) => e instanceof MasccError && e.code === 'invalid');
});

test("reloadPolicy(): what changed and when it applies, once; the stream's `policy` event says the same", async () => {
  const { sb, m } = await setup();
  const local = path.join(sb.stateDir(), 'policy.json');
  fs.writeFileSync(local, JSON.stringify({ version: 1, profile: 'isolation' }));
  await m.reloadPolicy(); // what mascc saw first (or the server's tick already did)
  const stream = m.events({ since: await m.revision(), kinds: ['policy'] });
  fs.writeFileSync(local, JSON.stringify({ version: 1, profile: 'awareness' }));
  const r = await m.reloadPolicy();
  assert.equal(r.profile, 'awareness');
  const [e] = await take(stream, 1);
  assert.equal(e?.kind, 'policy', JSON.stringify(e));
  assert.equal(e?.work, null);
  assert.ok((e?.atOnce as string[]).includes('signals.events'), JSON.stringify(e));
  assert.equal(e?.profile, 'awareness');
  if (r.changed) assert.ok(r.atOnce.includes('signals.events') && r.summary.startsWith('The policy changed from the isolation profile'), JSON.stringify(r));
  const again = await m.reloadPolicy();
  assert.equal(again.changed, false);
  assert.deepEqual(again.keys, []);
});
