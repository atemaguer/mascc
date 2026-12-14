// The hook through the running server (`m.hook`, the gRPC Hook call): one server takes the hook events of several
// agents, users and workspaces, each with its own identity in the request (no process per event, no environment
// digest to match), and `on('ready')` hears the harness's `ready_to_land` events.

import assert from 'node:assert/strict';
import { after, test } from 'node:test';
import { open, type Mascc } from '../src/index.js';
import { git, Sandbox, until } from './helpers.js';

process.env.MASCC_DAEMON = 'sync'; // the server's readiness checks run inside the event that starts them

const opened: Mascc[] = [];
const sandboxes: Sandbox[] = [];
after(async () => {
  for (const m of opened) await m.close();
  for (const sb of sandboxes) sb.cleanup();
});

const APP = 'def foo(a):\n    return a\n\n\ndef bar():\n    return foo(1)\n';

function payload(event: string, session: string, cwd: string, tool: string, input: Record<string, unknown>, id: string, response?: unknown) {
  const p: Record<string, unknown> = { hook_event_name: event, session_id: session, cwd, transcript_path: `${cwd}/.t-${session}.jsonl`, permission_mode: 'default', tool_name: tool, tool_input: input, tool_use_id: id };
  if (response !== undefined) p.tool_response = response;
  return p;
}

let n = 0;
/** One tool call (Pre, then `run`, then Post) through m.hook; the two answers' context. */
async function call(m: Mascc, who: { session: string; cwd: string; agent?: string; owner?: string }, tool: string, input: Record<string, unknown>, run: () => void = () => {}): Promise<string> {
  const id = `toolu_${++n}`;
  const o = { agent: who.agent, owner: who.owner };
  const pre = await m.hook(payload('PreToolUse', who.session, who.cwd, tool, input, id), o);
  run();
  const post = await m.hook(payload('PostToolUse', who.session, who.cwd, tool, input, id, { success: true }), o);
  const ctx = (r: typeof pre) => String((r.output?.hookSpecificOutput as Record<string, unknown> | undefined)?.additionalContext ?? '');
  return ctx(pre) + ctx(post);
}

test('one server takes the hooks of two agents with their own labels and owners; the warning names the other one', async () => {
  const sb = new Sandbox({ files: { 'src/app.py': APP, 'README.md': '# demo\n' } });
  sandboxes.push(sb);
  const m = await open(sb.main);
  opened.push(m);
  const alice = { session: 'chat-alice', cwd: sb.wt('a'), agent: 'alice-agent', owner: 'alice' };
  const bob = { session: 'chat-bob', cwd: sb.wt('b'), agent: 'bob-agent', owner: 'bob' };
  const before = (await m.status()).hooks;
  await call(m, alice, 'Read', { file_path: `${alice.cwd}/src/app.py` });
  await call(m, bob, 'Read', { file_path: `${bob.cwd}/src/app.py` });
  await call(m, bob, 'Edit', { file_path: `${bob.cwd}/src/app.py`, old_string: 'def foo(a):', new_string: 'def foo(a, b):' }, () => {
    sb.write(bob.cwd, 'src/app.py', APP.replace('def foo(a):', 'def foo(a, b):'));
  });
  // alice only read it: bob's change is a stale read, in the digest (spec/policy.md "Signals"). The end of her turn is a
  // natural break; the digest comes at her next prompt's first tool call (spec/hooks.md "Warning delivery").
  const same = await call(m, alice, 'Read', { file_path: `${alice.cwd}/README.md` });
  assert.doesNotMatch(same, /bob-agent/, `a stale read does not interrupt: ${same}`);
  assert.equal((await m.endTurn(alice.cwd, alice.session, { agent: alice.agent, owner: alice.owner })).exit, 0);
  const next = await call(m, alice, 'Read', { file_path: `${alice.cwd}/README.md` });
  assert.match(next, /bob-agent/, next);
  assert.match(next, /user bob/, `the envelope names the person: ${next}`);
  assert.equal((await m.status()).hooks - before, 11, 'every event ran in the server');
});

test('two chats of one owner in one workspace are one party: no note about another agent', async () => {
  const sb = new Sandbox({ files: { 'src/app.py': APP, 'README.md': '# demo\n' } });
  sandboxes.push(sb);
  const m = await open(sb.main);
  opened.push(m);
  const c1 = { session: 'chat-1', cwd: sb.wt('a'), owner: 'alice' };
  const c2 = { session: 'chat-2', cwd: sb.wt('a'), owner: 'alice' };
  await m.hook({ hook_event_name: 'SessionStart', session_id: c1.session, cwd: c1.cwd, source: 'startup' }, { owner: 'alice' });
  await call(m, c1, 'Read', { file_path: `${c1.cwd}/src/app.py` });
  const start = await m.hook({ hook_event_name: 'SessionStart', session_id: c2.session, cwd: c2.cwd, source: 'startup' }, { owner: 'alice' });
  assert.doesNotMatch(start.stdout, /same checkout/, start.stdout);
  const said = await call(m, c2, 'Read', { file_path: `${c2.cwd}/README.md` });
  assert.doesNotMatch(said, /same checkout/, said);
  // Another owner in that checkout is another agent.
  const other = await m.hook({ hook_event_name: 'SessionStart', session_id: 'chat-bob', cwd: c1.cwd, source: 'startup' }, { owner: 'bob' });
  assert.match(other.stdout, /same checkout/, other.stdout);
});

test("automation.lander harness: on('ready') hears ready_to_land; endTurn lands with automation.landing on-turn", async () => {
  const sb = new Sandbox({ files: { 'src/app.py': APP, 'README.md': '# demo\n' }, policy: { version: 1, profile: 'isolation', automation: { landing: 'on-turn' } } });
  sandboxes.push(sb);
  const m = await open(sb.main);
  opened.push(m);
  const ready: unknown[] = [];
  m.on('ready', (e) => ready.push(e));
  const a = { session: 'chat-a', cwd: sb.wt('a'), owner: 'alice' };
  await call(m, a, 'Edit', { file_path: `${a.cwd}/README.md`, old_string: '# demo', new_string: '# demo two' }, () => sb.write(a.cwd, 'README.md', '# demo two\n'));
  const said = await call(m, a, 'Bash', { command: 'git commit -am readme' }, () => git(a.cwd, ['commit', '-qam', 'readme']));
  assert.doesNotMatch(said, /mascc land|Ready to land/, said);
  assert.ok(await until(() => ready.length > 0, 10000), 'a ready_to_land event');
  const e = ready[0] as { event: string; detail: { target: string; branch: string } };
  assert.equal(e.event, 'ready_to_land');
  assert.equal(e.detail.target, 'main');
  const main0 = git(sb.main, ['rev-parse', 'main']);
  await m.endTurn(a.cwd, a.session, { owner: 'alice' });
  assert.ok(await until(() => git(sb.main, ['rev-parse', 'main']) !== main0, 10000), 'the end of the turn landed the work');
  assert.match(git(sb.main, ['show', 'main:README.md']), /demo two/);
});

test("automation.lander harness: a write after the harness's prepare tells the agent nothing; on('unprepared') hears it", async () => {
  const sb = new Sandbox({ files: { 'src/app.py': APP, 'README.md': '# demo\n' }, policy: { version: 1, profile: 'isolation', automation: { landing: 'manual' } } });
  sandboxes.push(sb);
  const m = await open(sb.main);
  opened.push(m);
  const voided: { event: string; txn?: number }[] = [];
  m.on('unprepared', (e) => voided.push(e));
  const a = { session: 'chat-a', cwd: sb.wt('a'), owner: 'alice' };
  await call(m, a, 'Edit', { file_path: `${a.cwd}/README.md`, old_string: '# demo', new_string: '# demo two' }, () => sb.write(a.cwd, 'README.md', '# demo two\n'));
  git(a.cwd, ['commit', '-qam', 'readme']);
  const t = await m.begin({ workspace: a.cwd, session: a.session, owner: 'alice' });
  const p = await t.prepare();
  assert.equal(p.prepared, true, JSON.stringify(p));
  const said = await call(m, a, 'Edit', { file_path: `${a.cwd}/README.md`, old_string: '# demo two', new_string: '# demo three' }, () => sb.write(a.cwd, 'README.md', '# demo three\n'));
  assert.doesNotMatch(said, /mascc prepare|`mascc /, said);
  assert.ok(await until(() => voided.length > 0, 10000), 'an unprepare event');
  assert.equal(voided[0].event, 'unprepare');
  assert.equal(voided[0].txn, t.id);
});
