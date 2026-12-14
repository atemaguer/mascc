// A coordinator on another machine (spec/grpc.md "Transport", "Authentication"; docs/several-machines.md): the client
// reaches it over TCP with TLS and a bearer token, given as options of `open` or as MASCC_SERVER, MASCC_TOKEN and
// MASCC_CA (or named by a clone joined with `mascc workspace join`), and nothing else of its API changes.
//
// One host simulates two machines: the coordinator (the sandbox's repository, `mascc serve --listen` on localhost) and
// machine m2, with its own HOME, state directory and MASCC_MACHINE, and a clone of the shared remote joined to the
// coordinator. This test process is m2 once the coordinator is set up (its environment is m2's for the SDK's mascc
// processes).

import assert from 'node:assert/strict';
import { spawn, type ChildProcess } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { after, before, test } from 'node:test';
import { MasccError, open, type Mascc } from '../src/index.js';
import { git, MASCC, mascc, mkdir, Sandbox, sandboxed } from './helpers.js';

let sb: Sandbox;
let server: ChildProcess;
let at = '';
let ca = '';
const tokens: Record<string, string> = {};
let clone = '';
let remote = '';
const opened: Mascc[] = [];

before(async () => {
  sb = new Sandbox();
  ca = mascc(sb.main, ['serve', '--tls-init']).stdout.trim();
  for (const u of ['alice', 'bob']) tokens[u] = mascc(sb.main, ['serve', '--token-add', u]).stdout.trim();
  remote = mascc(sb.main, ['workspace', 'remote']).stdout.trim();
  server = spawn(MASCC, ['serve', '--exit-with', String(process.pid), '--listen', '127.0.0.1:0'], { cwd: sandboxed(sb.main), env: process.env, stdio: ['ignore', 'ignore', 'pipe'] });
  at = await new Promise<string>((resolve, reject) => {
    let buf = '';
    server.stderr!.on('data', (d: Buffer) => {
      buf += d.toString();
      const m = /https:\/\/(127\.0\.0\.1:\d+)/.exec(buf);
      if (m) resolve(m[1]);
    });
    server.on('exit', (c) => reject(new Error(`mascc serve exited ${c}: ${buf}`)));
  });
  // From here on this process is machine m2.
  const home = path.join(sb.base, 'm2', 'home');
  mkdir(home);
  Object.assign(process.env, { HOME: home, MASCC_HOME: path.join(home, '.mascc'), MASCC_MACHINE: 'm2', MASCC_FORWARD_LINGER_MS: '2000' });
  clone = path.join(sb.base, 'm2', 'clone');
  const j = mascc(sb.base, ['workspace', 'join', clone, '--server', at, '--remote', remote, '--token', tokens.bob, '--ca', ca, '--branch', 'm2', '--agent', 'none']);
  assert.equal(j.code, 0, j.stdout + j.stderr);
  clone = fs.realpathSync(clone);
});

after(async () => {
  for (const m of opened) await m.close();
  server?.kill();
  sb?.cleanup();
});

async function opn(dir: string, o: Parameters<typeof open>[1] = {}): Promise<Mascc> {
  const m = await open(dir, o);
  opened.push(m);
  return m;
}

test('open with server, token and ca, and work in a joined clone', async () => {
  const m = await opn(clone, { server: at, token: tokens.bob, ca });
  const t = await m.begin({ workspace: clone, agent: 'bob' });
  assert.match(t.workspaceId, /^ws-[0-9a-f]{16}$/);
  const app = path.join(clone, 'src/app.py');
  await t.observe({ kind: 'read', path: 'src/app.py', content: fs.readFileSync(app, 'utf8') });
  const before = fs.readFileSync(app, 'utf8');
  const after = before.replace('def foo(a):', 'def foo(a, b):');
  fs.writeFileSync(app, after);
  await t.observe({ kind: 'write', path: 'src/app.py', before, after });
  assert.ok(Array.isArray(await t.validate({ live: true })));
  assert.notEqual(await t.lease(), null);
});

test('the joined clone, or the environment, names the coordinator', async () => {
  const m = await opn(clone);
  const t = await m.begin({ workspace: clone });
  assert.match(t.workspaceId, /^ws-/);
  const env = { ...process.env, MASCC_SERVER: at, MASCC_TOKEN: tokens.bob, MASCC_CA: ca };
  const m2 = await opn(sb.base, { env });
  assert.ok((await m2.revision()) >= 0);
});

test('no token, a wrong token, or an untrusted certificate is refused', async () => {
  await assert.rejects(open(sb.base, { server: at, token: '0123456789abcdef0123456789abcdef', ca }), (e: unknown) => e instanceof MasccError && e.code === 'unauthenticated');
  await assert.rejects(open(sb.base, { server: at, ca }), (e: unknown) => e instanceof MasccError && e.code === 'unauthenticated');
  // Another self-signed certificate (another repository's): the server's is not signed by it.
  const repo = path.join(sb.base, 'other');
  mkdir(repo);
  git(repo, ['init', '-q']);
  assert.equal(mascc(repo, ['setup', '--no-hooks']).code, 0);
  const other = mascc(repo, ['serve', '--tls-init']).stdout.trim();
  await assert.rejects(open(clone, { server: at, token: tokens.bob, ca: other }), (e: unknown) => e instanceof MasccError && e.code === 'connection');
});

test("another user's workspace is refused", async () => {
  const m = await opn(clone, { server: at, token: tokens.alice, ca });
  await assert.rejects(
    (async () => {
      const t = await m.begin({ workspace: clone });
      await t.observe({ kind: 'read', path: 'src/app.py', content: 'x\n' });
    })(),
    (e: unknown) => e instanceof MasccError && e.code === 'forbidden',
  );
});

test('a joined clone publishes with the Publish call, without the mascc binary', async () => {
  // git() refuses a clone that was not made (an empty or missing path), instead of running in this process's cwd.
  git(clone, ['commit', '-q', '--allow-empty', '-m', 'bob: a commit of the clone']);
  const head = git(clone, ['rev-parse', 'HEAD']);
  const m = await opn(clone, { server: at, token: tokens.bob, ca, mascc: path.join(clone, 'no-such-mascc') });
  const t = await m.begin({ workspace: clone, agent: 'bob' });
  const app = path.join(clone, 'src/app.py');
  const before = fs.readFileSync(app, 'utf8');
  const after = before.replace('def foo(a', 'def foo(z, a');
  fs.writeFileSync(app, after);
  fs.writeFileSync(path.join(clone, 'src/new_ts.py'), 'y = 2\n');
  await t.observe({ kind: 'write', path: 'src/app.py', before, after });
  const wip = git(sb.main, ['rev-parse', `refs/mascc/wip/${t.workspaceId}`]);
  assert.equal(git(sb.main, ['rev-parse', `${wip}^`]), head);
  assert.match(git(sb.main, ['show', `${wip}:src/app.py`]), /def foo\(z, a/);
  assert.equal(git(sb.main, ['show', `${wip}:src/new_ts.py`]), 'y = 2');
  assert.equal(git(sb.main, ['ls-remote', remote, `refs/mascc/wip/${t.workspaceId}`]).split(/\s+/)[0], wip);
});
