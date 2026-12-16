// A warning about another host's work (spec/distributed.md §2 "Another host's work in a warning"): two hosts, each
// with its own state directory and MASCC_MACHINE and its own bare repository cloned from one bare remote, an attached
// work on each, `mascc sync --once` between them. The warning's envelope names the other work's host and its global id
// (`who.host`, `who.work`); no text names them.

import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import path from 'node:path';
import { after, test } from 'node:test';
import { open, type Mascc } from '../src/index.js';
import { git, MASCC, mkdir, Sandbox, sandboxed } from './helpers.js';

const opened: Mascc[] = [];
const sandboxes: Sandbox[] = [];
after(async () => {
  for (const m of opened) await m.close();
  for (const sb of sandboxes) sb.cleanup();
});

const X = Array.from({ length: 30 }, (_, i) => `line ${i + 1} of x\n`).join('');

/** A host: its state directory and machine name, its bare repository cloned from the remote. */
class Host {
  readonly env: NodeJS.ProcessEnv;
  readonly repo: string;

  constructor(
    private readonly sb: Sandbox,
    remote: string,
    readonly name: string,
  ) {
    const home = mkdir(path.join(sb.base, `host-${name}`, '.mascc'));
    this.env = { ...process.env, MASCC_HOME: home, MASCC_MACHINE: name };
    this.repo = path.join(sb.base, `host-${name}`, 'repo.git');
    git(sb.base, ['clone', '-q', '--bare', remote, this.repo]);
    this.mascc(['setup', '--no-hooks']);
  }

  mascc(args: string[]): string {
    const r = spawnSync(MASCC, args, { cwd: sandboxed(this.repo), env: this.env, encoding: 'utf8' });
    assert.equal(r.status, 0, `mascc ${args.join(' ')} on ${this.name}: ${r.stdout}${r.stderr}`);
    return r.stdout;
  }

  /** A checkout of `base` attached for `task`: its directory and workspace id. */
  attach(base: string, task: string, agent: string): { dir: string; ws: string } {
    const dir = mkdir(path.join(this.sb.base, `host-${this.name}`, 'attempt'));
    this.sb.write(dir, 'src/x.txt', X);
    const ws = this.mascc(['workspace', 'attach', dir, '--repo', this.repo, '--base', base, '--task', task, '--agent', agent]).trim();
    return { dir, ws };
  }

  async open(): Promise<Mascc> {
    const m = await open(this.repo, { env: this.env });
    opened.push(m);
    return m;
  }
}

let n = 0;
/** One Claude Code tool call of an attached work's agent through the server's hook (what a host logs and syncs). */
async function toolCall(m: Mascc, w: { dir: string; ws: string; agent: string }, tool: string, input: Record<string, unknown>, run: () => void = () => {}): Promise<void> {
  const id = `toolu_hosts_${++n}`;
  for (const event of ['PreToolUse', 'PostToolUse']) {
    if (event === 'PostToolUse') run();
    const p: Record<string, unknown> = { hook_event_name: event, session_id: `s-${w.agent}`, cwd: w.dir, transcript_path: `${w.dir}/.t.jsonl`, permission_mode: 'default', tool_name: tool, tool_input: input, tool_use_id: id };
    if (event === 'PostToolUse') p.tool_response = { success: true };
    const r = await m.hook(p, { agent: w.agent, task: `t/${w.agent}-x`, workspace: w.ws });
    assert.equal(r.exit, 0, r.stderr);
  }
}

test("a warning about another host's work names its host and global id in the envelope, never in the text", async () => {
  const sb = new Sandbox({ files: { 'src/x.txt': X, 'README.md': '# demo\n' }, workspaces: [], setup: false });
  sandboxes.push(sb);
  const remote = path.join(sb.base, 'remote.git');
  git(sb.base, ['clone', '-q', '--bare', sb.main, remote]);
  const base = git(remote, ['rev-parse', 'main']);
  const ha = new Host(sb, remote, 'ha');
  const hb = new Host(sb, remote, 'hb');
  const alice = { ...ha.attach(base, 't/alice-x', 'alice'), agent: 'alice' };
  const bob = { ...hb.attach(base, 't/bob-x', 'bob'), agent: 'bob' };

  // Bob on hb, then Alice on ha, both rewrite line 12 of x; hb applies ha's log.
  const edit = async (m: Mascc, w: typeof alice) => {
    const file = path.join(w.dir, 'src/x.txt');
    const now = `${w.agent} rewrote line 12\n`;
    await toolCall(m, w, 'Read', { file_path: file });
    await toolCall(m, w, 'Edit', { file_path: file, old_string: 'line 12 of x\n', new_string: now }, () => sb.write(w.dir, 'src/x.txt', X.replace('line 12 of x\n', now)));
  };
  await edit(await hb.open(), bob);
  await edit(await ha.open(), alice);
  ha.mascc(['sync', '--once']);
  hb.mascc(['sync', '--once']);

  const m = await hb.open();
  const t = await m.begin({ workspace: bob.ws, agent: 'bob', task: 't/bob-x', session: 's-bob' });
  const ws = await t.invalidations({ digest: true });
  const w = ws.find((x) => x.path === 'src/x.txt');
  assert.ok(w?.envelope, `a warning about x, with its envelope: ${JSON.stringify(ws)}`);
  const who = w.envelope.who;
  assert.equal(who.agent, 'alice', JSON.stringify(who));
  assert.equal(who.host, 'ha', `the host that continues alice's work: ${JSON.stringify(who)}`);
  assert.match(who.work ?? '', /^ha:\d+$/, `its global id: ${JSON.stringify(who)}`);
  const text = m.format(ws);
  assert.ok(!text.includes(who.work!), `no text names the global id: ${text}`);
});

test('an agent that reports only through observe() is warned about on the other host, both ways', async () => {
  // Work reported through the SDK alone (begin and observe, no hook) is in its host's log and syncs, as hook events do
  // (spec/distributed.md §3 "The log format", spec/sdk.md). Both agents stay at work, their SDKs open: a closed SDK
  // ends its sessions' leases, and an expired work's undelivered warnings are withdrawn, on one machine as on two.
  const sb = new Sandbox({ files: { 'src/x.txt': X, 'README.md': '# demo\n' }, workspaces: [], setup: false });
  sandboxes.push(sb);
  const remote = path.join(sb.base, 'remote.git');
  git(sb.base, ['clone', '-q', '--bare', sb.main, remote]);
  const base = git(remote, ['rev-parse', 'main']);
  const ha = new Host(sb, remote, 'ha');
  const hb = new Host(sb, remote, 'hb');
  const alice = { ...ha.attach(base, 't/alice-x', 'alice'), agent: 'alice' };
  const bob = { ...hb.attach(base, 't/bob-x', 'bob'), agent: 'bob' };

  const edit = async (m: Mascc, w: typeof alice) => {
    const t = await m.begin({ workspace: w.ws, agent: w.agent, task: `t/${w.agent}-x`, session: `s-${w.agent}` });
    await t.observe({ kind: 'read', path: 'src/x.txt', content: X });
    const now = X.replace('line 12 of x\n', `${w.agent} rewrote line 12\n`);
    sb.write(w.dir, 'src/x.txt', now);
    await t.observe({ kind: 'write', path: 'src/x.txt', before: X, after: now });
    return t;
  };
  const mb = await hb.open();
  const tb = await edit(mb, bob);
  const ma = await ha.open();
  const ta = await edit(ma, alice);
  // ha pushes alice's log; hb applies it and pushes bob's; ha applies bob's.
  ha.mascc(['sync', '--once']);
  hb.mascc(['sync', '--once']);
  ha.mascc(['sync', '--once']);

  const told = async (m: Mascc, t: typeof tb, other: string, host: string) => {
    const ws = await t.invalidations({ digest: true });
    const w = ws.find((x) => x.path === 'src/x.txt');
    assert.ok(w?.envelope, `${t.agent} is told about ${other}'s work: ${JSON.stringify(ws)}`);
    const who = w.envelope.who;
    assert.equal(who.agent, other, JSON.stringify(who));
    assert.equal(who.host, host, JSON.stringify(who));
    assert.match(who.work ?? '', new RegExp(`^${host}:\\d+$`), JSON.stringify(who));
    assert.ok(!m.format(ws).includes(who.work!), m.format(ws));
  };
  await told(mb, tb, 'alice', 'ha');
  await told(ma, ta, 'bob', 'hb');
});
