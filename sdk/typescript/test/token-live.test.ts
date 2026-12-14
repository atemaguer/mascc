// Tokens minted in TypeScript against a real board over TCP (spec/board.md §9.2, §9.6): `mascc board serve --listen`
// with its own TLS certificate and project key, made by `--tls-init --key-init` in a temporary directory (its
// MASCC_HOME, HOME and cwd). A token minted here from the project's key file is accepted; one `mascc board token`
// mints verifies here and narrows here; a host system's own key, added to the keys file, is accepted within its
// scope; an expired token, another key's and another project's are refused. With no mascc program the file is one
// skipped test that says why (as board-live.test.ts). Run under Node and Bun (npm test).

import assert from 'node:assert/strict';
import { spawn, spawnSync, type ChildProcess } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { after, before, test } from 'node:test';
import {
  addKey, Board, BoardError, connect, ForbiddenError, Keyring, now, parseCapabilities, SigningKey, UnauthenticatedError,
} from '../src/board/index.js';
import { program, shortTemp } from './board-server.js';

const PROJECT = 'sdk-ts-tok';
const found = program();

if ('why' in found) {
  if (process.versions.bun) console.log(`live token tests skipped: ${found.why}`);
  test('live token tests (against `mascc board serve --listen`)', { skip: found.why }, () => {});
} else {
  define(found.bin);
}

function define(bin: string): void {
  const dir = shortTemp();
  const env = { ...process.env, MASCC_HOME: dir, HOME: dir };
  const pdir = path.join(dir, 'boards', PROJECT);
  const keyFile = path.join(pdir, 'signing-key.json');
  const keysFile = path.join(pdir, 'keys.json');
  const ca = path.join(pdir, 'tls', 'cert.pem');
  const tenant = { org: 'local', project: PROJECT };
  let server: ChildProcess | null = null;
  let address = '';
  const open: Board[] = [];

  const mascc = (args: string[]) => {
    const r = spawnSync(bin, args, { cwd: dir, env, encoding: 'utf8', timeout: 30_000 });
    assert.equal(r.status, 0, `mascc ${args.join(' ')}: ${r.stderr}`);
    return r.stdout;
  };

  before(async () => {
    mascc(['board', 'serve', '--project', PROJECT, '--tls-init', '--key-init']);
    // The tokens' maps are what is tested: TCP callers keep the local implicit grant (spec/board.md §9.3).
    const c = spawn(bin, ['board', 'serve', '--project', PROJECT, '--listen', '127.0.0.1:0', '--tcp-implicit-grant'], { cwd: dir, env, stdio: ['ignore', 'ignore', 'pipe'] });
    server = c;
    let log = '';
    let exited: number | null = null;
    c.on('exit', (code) => (exited = code ?? -1));
    c.stderr!.on('data', (d: Buffer) => (log += d.toString()));
    const until = Date.now() + 20_000;
    for (;;) {
      const m = /https:\/\/(127\.0\.0\.1:\d+)/.exec(log);
      if (m) {
        address = m[1]!;
        break;
      }
      if (exited !== null) throw new Error(`mascc board serve exited ${exited}: ${log}`);
      if (Date.now() > until) throw new Error(`mascc board serve did not listen within 20 s: ${log}`);
      await new Promise((r) => setTimeout(r, 20));
    }
  });

  after(async () => {
    for (const b of open) b.close();
    const c = server;
    if (c && c.exitCode === null && c.signalCode === null) {
      await new Promise<void>((resolve) => {
        c.once('exit', () => resolve());
        c.kill('SIGTERM');
        setTimeout(() => c.kill('SIGKILL'), 10_000).unref();
      });
    }
    fs.rmSync(dir, { recursive: true, force: true });
  });

  async function board(token: string): Promise<Board> {
    const b = await connect(address, token, { ca });
    open.push(b);
    return b;
  }

  async function refused(p: Promise<unknown>, cls: abstract new (...a: never[]) => BoardError): Promise<BoardError> {
    try {
      await p;
    } catch (e) {
      assert.ok(e instanceof cls, `expected ${cls.name}, got ${(e as Error).name}: ${(e as Error).message}`);
      return e;
    }
    assert.fail(`expected ${cls.name}, it succeeded`);
  }

  test('live: a token minted in TypeScript from the project key file is accepted over TCP', async () => {
    const key = SigningKey.load(keyFile);
    assert.deepEqual(key.tenant, tenant);
    const { token } = key.mint({ principal: 'ada', profile: 'ts', caps: 'tok/=read,post', ttl: 600 });
    const b = await board(token);
    assert.deepEqual({ ...b.hello.caller! }, { principal: 'ada', profile: 'ts', kind: 'person' });
    const { item } = await b.post('tok/a', 'minted in TypeScript');
    assert.equal(item.text, 'minted in TypeScript');
    await refused(b.post('ops', 'not in the token'), ForbiddenError);
    // A service principal.
    const svc = await board(key.mint({ principal: 'service:relay', ttl: 60 }).token);
    assert.deepEqual({ ...svc.hello.caller! }, { principal: 'relay', profile: '', kind: 'service' });
  });

  test('live: a token `mascc board token` mints verifies in TypeScript, and narrowed here it is accepted and never wider', async () => {
    const out = JSON.parse(mascc(['board', 'token', '--project', PROJECT, 'bo', '--profile', 'gx', '--caps', 'tok/=read,post,label', '--ttl', '600', '--json']));
    const ring = Keyring.load(keysFile);
    const v = ring.verify(out.token);
    assert.equal(v.actor, 'gx via bo');
    assert.equal(v.claims.sub, 'person:bo');
    assert.deepEqual(v.caps, parseCapabilities('tok/=read,post,label'));
    assert.equal(v.claims.exp - v.claims.iat, 600);
    assert.equal(v.claims.exp, out.expiresAt);
    assert.ok(Math.abs(v.claims.iat - now()) < 60);

    const key = SigningKey.load(keyFile);
    const child = key.narrow(out.token, { caps: 'tok/n/=read,manage;ops/=all', ttl: 3600 });
    const cv = ring.verify(child.token);
    assert.deepEqual(cv.caps, { 'tok/n/': 'read' }, 'the parent\'s ∩ the asked');
    assert.ok(cv.claims.exp <= v.claims.exp, 'never outlives its parent');
    assert.equal(cv.actor, 'gx via bo', 'the profile and principal stay');
    const parent = await board(out.token);
    await parent.post('tok/n', 'from the parent');
    const b = await board(child.token);
    assert.deepEqual({ ...b.hello.caller! }, { principal: 'bo', profile: 'gx', kind: 'person' });
    const r = await b.read({ channel: 'tok/n' });
    assert.ok(r.items.some((i) => i.text === 'from the parent'), 'it reads where it may');
    await refused(b.post('tok/n', 'a narrowed token cannot post'), ForbiddenError);
    await refused(b.read({ channel: 'ops' }), ForbiddenError);
  });

  test("live: a host system's own key, added to the keys file, is accepted within its scope", async () => {
    const host = SigningKey.generate(tenant, { caps: parseCapabilities('tok/host/=read,post'), principals: ['service:relay'], max_ttl: 3600 });
    addKey(keysFile, host.record());
    const keyFile2 = path.join(dir, 'host-key.json');
    host.save(keyFile2);
    const { token } = SigningKey.load(keyFile2).mint({ principal: 'service:relay', profile: 'run-1', caps: '*=all', ttl: 600 });
    // The server reads the keys file again when it changes.
    let b: Board | undefined;
    for (const until = Date.now() + 10_000; !b; ) {
      try {
        b = await board(token);
      } catch (e) {
        if (!(e instanceof UnauthenticatedError) || Date.now() > until) throw e;
        await new Promise((r) => setTimeout(r, 100));
      }
    }
    assert.deepEqual({ ...b.hello.caller! }, { principal: 'relay', profile: 'run-1', kind: 'service' });
    await b.post('tok/host/x', 'within the host key');
    await refused(b.post('tok/other', 'asked for *, bounded by the key the board holds'), ForbiddenError);
  });

  test('live: a token minted for one board opens that board and is refused on the others', async () => {
    const key = SigningKey.load(keyFile);
    // The host makes the board (an Open with manage), then hands a sandbox a token for it alone.
    open.push(await connect(address, key.mint({ principal: 'service:host', ttl: 60 }).token, { ca, board: 'wb-ts' }));
    const { token } = key.mint({ principal: 'ada', caps: 'tok/=read,post', boards: ['wb-ts'], ttl: 600 });
    const b = await connect(address, token, { ca, board: 'wb-ts' });
    open.push(b);
    await b.post('tok/b', 'on its own board');
    for (const other of ['main', 'wb-other']) {
      const e = await refused(connect(address, token, { ca, board: other }), ForbiddenError);
      assert.equal(e.reason, 'board', e.message);
      assert.equal(e.decidedBy, 'token');
      assert.match(e.message, /wb-ts/);
      assert.match(e.next, /--board/);
    }
    await refused(connect(address, token, { ca }), ForbiddenError);
    // Minted by mascc with --board, the same.
    const out = JSON.parse(mascc(['board', 'token', '--project', PROJECT, 'bo', '--board', 'wb-cli', '--json']));
    assert.deepEqual(out.boards, ['wb-cli']);
    assert.deepEqual(Keyring.load(keysFile).verify(out.token).claims.brd, ['wb-cli']);
    const c = await connect(address, out.token, { ca, board: 'wb-cli' });
    open.push(c);
    await refused(connect(address, out.token, { ca, board: 'wb-ts' }), ForbiddenError);
  });

  test('live: an expired token, an unknown key and another project are refused', async () => {
    const key = SigningKey.load(keyFile);
    await refused(board(key.mint({ principal: 'ada', ttl: 60 }, now() - 1000).token), UnauthenticatedError);
    const stranger = SigningKey.generate(tenant);
    await refused(board(stranger.mint({ principal: 'ada', ttl: 60 }).token), UnauthenticatedError);
    // The project's own key id and seed, but another project in the token: the key's tenant does not match it.
    const other = SigningKey.fromSeed(key.id, { org: 'local', project: 'elsewhere' }, key.scope, key.seed());
    await refused(board(other.mint({ principal: 'ada', ttl: 60 }).token), UnauthenticatedError);
    // Still good: a fresh one.
    assert.equal((await board(key.mint({ principal: 'ada', ttl: 60 }).token)).hello.caller!.principal, 'ada');
  });
}
