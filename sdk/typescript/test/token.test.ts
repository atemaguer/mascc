// Keys and tokens in process (src/board/token.ts, spec/board.md §9.6), without mascc: the spec's test vector (which
// mascc-identity's own test pins too, so both sign the same bytes), minting, narrowing that never widens, expiry
// with the skew allowance, tampering, capability maps, and the key files. token-live.test.ts checks the same
// against `mascc board serve --listen` and `mascc board token`. Run under Node and Bun (npm test).

import assert from 'node:assert/strict';
import crypto from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { after, test } from 'node:test';
import {
  addKey, allScope, capabilitiesAllow, capabilitiesWithin, intersectCapabilities, Keyring, parseCapabilities, readKeys, SigningKey, TokenError, tokenAllowsBoard, DEFAULT_SKEW,
  MAX_TOKEN, now, VERBS, type Capabilities, type Claims, type KeyScope, type TokenErrorCode,
} from '../src/board/index.js';

const T0 = 1_800_000_000;
const LOCAL = { org: 'local', project: 'local' };
const tmp = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), 'mascc-ts-token-')));
after(() => fs.rmSync(tmp, { recursive: true, force: true }));

const key = (scope: KeyScope = allScope(), id = 'k1', seed = 7) => SigningKey.fromSeed(id, LOCAL, scope, Buffer.alloc(32, seed));
const ringOf = (...ks: SigningKey[]) => {
  const r = new Keyring();
  ks.forEach((k) => r.add(k.record()));
  return r;
};
const scope = (caps: string, extra: Partial<KeyScope> = {}): KeyScope => ({ caps: parseCapabilities(caps), max_ttl: 12 * 3600, ...extra });

function refused(f: () => unknown, code: TokenErrorCode): TokenError {
  try {
    f();
  } catch (e) {
    assert.ok(e instanceof TokenError, String(e));
    assert.equal(e.code, code, e.message);
    return e;
  }
  assert.fail(`expected ${code}, it succeeded`);
}

const VECTOR =
  'mascc1.k1.eyJ2IjoxLCJ0Ijp7Im9yZyI6ImxvY2FsIiwicHJvamVjdCI6ImRlbW8ifSwic3ViIjoicGVyc29uOmFkYSIsInByZiI6ImZ4IiwiaWF0IjoxODAwMDAwMDAwLCJleHAiOjE4MDAwMDA2MDAsImNhcCI6eyJkZXYvIjoicmVhZCxwb3N0IiwiZGV2L3Jldmlld3MiOiJsYWJlbCJ9LCJqdGkiOiJBQUVDQXdRRkJnY0kiLCJleHQiOnsiYXR0ZW1wdCI6ImEtMSJ9fQ.wHYf0Kpx8mIfITA9MaAZAiLp70x-OX6QJc80KzSXQ9rSdeNeHGa0IsL0jkoKD_bl9eF_ELoMeLw6GFpzU5HMDw';

test("the spec's test vector: the same key and claims sign to the same bytes as mascc-identity", () => {
  const demo = { org: 'local', project: 'demo' };
  const k = SigningKey.fromSeed('k1', demo, { caps: { 'dev/': 'all' }, max_ttl: 3600 }, Buffer.alloc(32, 7));
  assert.equal(JSON.stringify(k.record()), '{"id":"k1","tenant":{"org":"local","project":"demo"},"public":"6kpsY-KcUgq-9VB7Ey7F-ZVHdq6-vnuSQh7qaRRG0iw","scope":{"caps":{"dev/":"all"},"max_ttl":3600}}');
  const claims: Claims = { v: 1, t: demo, sub: 'person:ada', prf: 'fx', iat: T0, exp: T0 + 600, cap: { 'dev/reviews': 'label', 'dev/': 'post,read' }, jti: 'AAECAwQFBgcI', ext: { attempt: 'a-1' } };
  assert.equal(k.sign(claims).token, VECTOR, 'the capability map is written in its canonical order and form');
  const v = ringOf(k).verify(VECTOR, T0 + 1);
  assert.deepEqual(v.claims, { ...claims, cap: { 'dev/': 'read,post', 'dev/reviews': 'label' } });
  assert.equal(v.actor, 'fx via ada');
  assert.equal(v.key, 'k1');
  assert.deepEqual(v.keyCaps, { 'dev/': 'all' });
  assert.deepEqual(Object.keys(v.claims), ['v', 't', 'sub', 'prf', 'iat', 'exp', 'cap', 'jti', 'ext']);
});

// The board-limited vector of spec/board.md §9.6 (mascc-identity's `the_specs_board_test_vector`).
const BOARD_VECTOR =
  'mascc1.k1.eyJ2IjoxLCJ0Ijp7Im9yZyI6ImxvY2FsIiwicHJvamVjdCI6ImRlbW8ifSwic3ViIjoicGVyc29uOmFkYSIsImlhdCI6MTgwMDAwMDAwMCwiZXhwIjoxODAwMDAwNjAwLCJjYXAiOnsiZGV2LyI6InJlYWQifSwiYnJkIjpbIndiLTciXSwianRpIjoiQUFFQ0F3UUZCZ2NJIn0.uSRSzM0GPAw2I05vmB6m3LJeOxkgb1nLE9OxpSwOnglKDTRyipgPnK9u-Hr04WX2H7vdpEkI15a7qtM1QyI4Bw';

test("the spec's board test vector: a token for one board signs to the same bytes as mascc-identity", () => {
  const demo = { org: 'local', project: 'demo' };
  const k = SigningKey.fromSeed('k1', demo, { caps: { 'dev/': 'all' }, max_ttl: 3600 }, Buffer.alloc(32, 7));
  const claims: Claims = { v: 1, t: demo, sub: 'person:ada', iat: T0, exp: T0 + 600, cap: { 'dev/': 'read' }, brd: ['wb-7'], jti: 'AAECAwQFBgcI' };
  assert.equal(k.sign(claims).token, BOARD_VECTOR);
  const v = ringOf(k).verify(BOARD_VECTOR, T0 + 1);
  assert.deepEqual(v.claims, claims);
  assert.deepEqual(Object.keys(v.claims), ['v', 't', 'sub', 'iat', 'exp', 'cap', 'brd', 'jti']);
  assert.ok(tokenAllowsBoard(v, 'wb-7') && !tokenAllowsBoard(v, 'main'));
  // The older vector has no brd: every board.
  assert.ok(tokenAllowsBoard(ringOf(k).verify(VECTOR, T0 + 1), 'main'));
});

test('a token limited to boards: minted, checked and narrowed, never gaining a board', () => {
  const k = key();
  const r = ringOf(k);
  const m = k.mint({ principal: 'ada', caps: '*=read', boards: ['wb-2', 'wb-1', 'wb-2'], ttl: 600 }, T0);
  assert.deepEqual(m.claims.brd, ['wb-1', 'wb-2'], 'by their bytes, once each');
  const body = Buffer.from(m.token.split('.')[2]!, 'base64url').toString();
  assert.ok(body.includes('"cap":{"*":"read"},"brd":["wb-1","wb-2"],"jti":'), body);
  const v = r.verify(m.token, T0);
  assert.ok(tokenAllowsBoard(v, 'wb-1') && tokenAllowsBoard(v.claims, 'wb-2') && !tokenAllowsBoard(v, 'main'));
  assert.ok(!('brd' in k.mint({ principal: 'ada', ttl: 60 }, T0).claims), 'no boards: no brd, every board');
  refused(() => k.mint({ principal: 'ada', boards: [], ttl: 60 }, T0), 'no_boards');
  refused(() => k.mint({ principal: 'ada', boards: ['Main'], ttl: 60 }, T0), 'malformed');
  refused(() => r.verify(k.sign({ ...m.claims, brd: [] }).token, T0), 'malformed');
  refused(() => r.verify(k.sign({ ...m.claims, brd: ['a/b'] }).token, T0), 'malformed');

  const free = k.mint({ principal: 'ada', ttl: 600 }, T0);
  assert.deepEqual(k.narrow(free.token, { boards: ['a', 'b'], ttl: 600 }, T0).claims.brd, ['a', 'b'], 'a parent with no limit takes the one given');
  assert.deepEqual(k.narrow(m.token, { boards: ['wb-2', 'wb-3'], ttl: 600 }, T0).claims.brd, ['wb-2'], "the parent's ∩ the asked");
  assert.deepEqual(k.narrow(m.token, { ttl: 600 }, T0).claims.brd, ['wb-1', 'wb-2'], "none asked: the parent's");
  refused(() => k.narrow(m.token, { boards: ['wb-3'], ttl: 600 }, T0), 'no_boards');
});

test('a minted token verifies and says what it was minted with', () => {
  const k = key();
  const m = k.mint({ principal: 'ada', profile: 'fx', caps: 'dev/=read,post', ttl: 600, ext: { attempt: 'a-1' } }, T0);
  assert.match(m.token, /^mascc1\.k1\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]{86}$/);
  assert.ok(m.token.length < 400, `small enough for a header: ${m.token.length} bytes`);
  const v = ringOf(k).verify(m.token, T0 + 1);
  assert.deepEqual(v.claims, m.claims);
  assert.equal(v.claims.sub, 'person:ada', 'a bare name is a person');
  assert.equal(v.actor, 'fx via ada');
  assert.equal(m.expiresAt, T0 + 600);
  assert.equal(v.claims.ext!.attempt, 'a-1');
  assert.ok(capabilitiesAllow(v.caps, 'dev/x', 'post'));
  assert.ok(!capabilitiesAllow(v.caps, 'ops', 'read'));
  assert.notEqual(k.mint({ principal: 'ada', profile: 'fx', caps: 'dev/=read,post', ttl: 600 }, T0).token, m.token, 'each token has its own id');
  assert.equal(ringOf(k).verify(k.mint({ principal: 'service:ci', ttl: 60 }, T0).token, T0).claims.sub, 'service:ci');
  // By this machine's clock.
  const fresh = k.mint({ principal: 'ada', ttl: 300 });
  assert.equal(ringOf(k).verify(fresh.token).actor, 'ada');
});

test('a token never has more than its key', () => {
  const k = key(scope('team/alpha/=read,post,claim;direct/=read'));
  const m = k.mint({ principal: 'ada', caps: '*=all', ttl: 60 }, T0);
  assert.deepEqual(m.claims.cap, parseCapabilities('team/alpha/=read,post,claim;direct/=read'), 'minted: the request ∩ the key');
  const v = ringOf(k).verify(m.token, T0);
  assert.ok(!capabilitiesAllow(v.caps, 'dev', 'read'));
  assert.ok(!capabilitiesAllow(v.caps, 'team/alpha', 'manage'));
  refused(() => k.mint({ principal: 'ada', caps: 'ops/=read', ttl: 60 }, T0), 'no_capabilities');
  assert.deepEqual(k.mint({ principal: 'ada', ttl: 60 }, T0).claims.cap, k.scope.caps, 'no caps asked for: the key\'s');

  // A minter that writes more than its key into a token: the verifier's record of the key still bounds it.
  const wide = key();
  const t = wide.mint({ principal: 'ada', caps: '*=all', ttl: 60 }, T0);
  const r = new Keyring();
  r.add({ ...wide.record(), scope: scope('dev/=read') });
  const w = r.verify(t.token, T0);
  assert.deepEqual(w.claims.cap, { '*': 'all' }, 'as signed');
  assert.deepEqual(w.caps, { 'dev/': 'read' }, 'as allowed');
  assert.ok(capabilitiesWithin(w.caps, w.keyCaps));
});

test('a key mints only for its principals and within its lifetime', () => {
  const k = key(scope('*=all', { principals: ['service:supertag'], max_ttl: 3600 }));
  assert.ok(k.mint({ principal: 'service:supertag', ttl: 3600 }, T0));
  refused(() => k.mint({ principal: 'ada', ttl: 60 }, T0), 'principal_not_allowed');
  refused(() => k.mint({ principal: 'service:supertag', ttl: 3601 }, T0), 'lifetime_too_long');
  refused(() => k.mint({ principal: 'service:supertag', ttl: 0 }, T0), 'malformed');
  refused(() => k.mint({ principal: 'service:supertag', ttl: 1.5 }, T0), 'malformed');
  refused(() => k.mint({ principal: 'robot:x', ttl: 60 }, T0), 'malformed');
  refused(() => k.mint({ principal: 'a b', ttl: 60 }, T0), 'malformed');
  refused(() => k.mint({ principal: 'service:supertag', profile: 'f x', ttl: 60 }, T0), 'malformed');
  refused(() => k.mint({ principal: 'service:supertag', ttl: 60, ext: Object.fromEntries([...Array(17).keys()].map((i) => [`k${i}`, 'v'])) }, T0), 'malformed');
  refused(() => k.mint({ principal: 'service:supertag', ttl: 60, ext: { a: 'x'.repeat(257) } }, T0), 'malformed');

  // The verifier checks both too, from its own record of the key.
  const wide = key(scope('*=all', { max_ttl: 86400 }));
  const long = wide.mint({ principal: 'ada', ttl: 86400 }, T0);
  const r = new Keyring();
  r.add({ ...wide.record(), scope: scope('*=all', { max_ttl: 3600 }) });
  refused(() => r.verify(long.token, T0), 'lifetime_too_long');
  const r2 = new Keyring();
  r2.add({ ...wide.record(), scope: scope('*=all', { principals: ['service:ci'] }) });
  refused(() => r2.verify(wide.mint({ principal: 'ada', ttl: 60 }, T0).token, T0), 'principal_not_allowed');
});

test("expiry is the verifier's clock with a small allowance", () => {
  const k = key();
  const r = ringOf(k);
  const m = k.mint({ principal: 'ada', ttl: 300 }, T0);
  assert.ok(r.verify(m.token, T0));
  assert.ok(r.verify(m.token, T0 + 299));
  assert.ok(r.verify(m.token, T0 + 300 + DEFAULT_SKEW - 1), 'within the skew allowance');
  refused(() => r.verify(m.token, T0 + 300 + DEFAULT_SKEW), 'expired');
  refused(() => r.verify(m.token, T0 + 10_000), 'expired');
  assert.ok(r.verify(m.token, T0 - DEFAULT_SKEW), "a minter's clock a little ahead");
  refused(() => r.verify(m.token, T0 - DEFAULT_SKEW - 1), 'not_yet_valid');
  const strict = new Keyring({ skew: 0 });
  strict.add(k.record());
  refused(() => strict.verify(m.token, T0 + 300), 'expired');
  assert.ok(strict.verify(m.token, T0 + 299));
  refused(() => r.verify(k.mint({ principal: 'ada', ttl: 300 }, now() - 1000).token), 'expired');
  assert.ok(r.verify(k.mint({ principal: 'ada', ttl: 300 }, now() - 100).token), 'by this machine\'s clock');
});

test('a tampered token is refused', () => {
  const k = key(scope('dev/=read'));
  const r = ringOf(k);
  const m = k.mint({ principal: 'ada', caps: 'dev/=read', ttl: 300 }, T0);
  const parts = m.token.split('.');
  assert.equal(parts.length, 4);
  const body = (c: Claims) => Buffer.from(JSON.stringify(c)).toString('base64url');
  // Rewritten claims (wider capabilities, another principal, a later expiry, a profile, ext), signature kept.
  for (const edit of [
    (c: Claims) => (c.cap = { '*': 'all' }),
    (c: Claims) => (c.sub = 'person:eve'),
    (c: Claims) => (c.exp += 3600),
    (c: Claims) => (c.prf = 'fx'),
    (c: Claims) => (c.ext = { attempt: 'other' }),
  ]) {
    const c = structuredClone(m.claims);
    edit(c);
    refused(() => r.verify(`${parts[0]}.${parts[1]}.${body(c)}.${parts[3]}`, T0), 'bad_signature');
  }
  // Every single changed character of the claims or the signature.
  const start = parts[0]!.length + parts[1]!.length + 2;
  for (let i = start; i < m.token.length; i++) {
    if (m.token[i] === '.') continue;
    const t = m.token.slice(0, i) + (m.token[i] === 'A' ? 'B' : 'A') + m.token.slice(i + 1);
    assert.throws(() => r.verify(t, T0), TokenError, `changed at ${i}`);
  }
  // Another key's signature, under this key's id.
  refused(() => r.verify(key(allScope(), 'k1', 8).mint({ principal: 'ada', ttl: 300 }, T0).token, T0), 'bad_signature');
  // A swapped key id: the key id is signed.
  const r2 = ringOf(k);
  r2.add({ ...k.record(), id: 'k2' });
  refused(() => r2.verify(`${parts[0]}.k2.${parts[2]}.${parts[3]}`, T0), 'bad_signature');
  // Not a token.
  for (const t of ['', 'mascc1', 'mascc1.k1.x', 'mascc2.k1.a.b', 'mascc1.k1.a.b.c', 'mascc1.bad key.a.b']) refused(() => r.verify(t, T0), 'malformed');
  refused(() => r.verify('a'.repeat(MAX_TOKEN + 1), T0), 'too_long');
  // A revoked key.
  const r3 = ringOf(k);
  assert.equal(r3.remove('k1')?.id, 'k1');
  refused(() => r3.verify(m.token, T0), 'unknown_key');
  // Signed bodies that are not claims as mascc-identity reads them (a field it does not know, a version it does not,
  // a wrong type, an expiry before the issue): refused though the signature is good.
  const signRaw = (claims: object) => {
    const signed = `mascc1.k1.${Buffer.from(JSON.stringify(claims)).toString('base64url')}`;
    const pk = crypto.createPrivateKey({ key: Buffer.concat([Buffer.from('302e020100300506032b657004220420', 'hex'), k.seed()]), format: 'der', type: 'pkcs8' });
    return `${signed}.${crypto.sign(null, Buffer.from(signed), pk).toString('base64url')}`;
  };
  assert.equal(r.verify(signRaw(m.claims), T0).actor, 'ada', 'the helper signs as the key does');
  for (const bad of [{ ...m.claims, nope: 1 }, { ...m.claims, v: 2 }, { ...m.claims, iat: '1' }, { ...m.claims, exp: T0 }, { ...m.claims, cap: { 'dev/': 'fly' } }, { ...m.claims, sub: 'ada' }]) {
    refused(() => r.verify(signRaw(bad), T0), 'malformed');
  }
});

test('a token is bound to its key\'s tenant', () => {
  const acme = { org: 'acme', project: 'web' };
  const k = SigningKey.fromSeed('k1', acme, allScope(), Buffer.alloc(32, 7));
  const m = k.mint({ principal: 'ada', ttl: 60 }, T0);
  assert.deepEqual(m.claims.t, acme);
  const r = new Keyring();
  r.add({ ...k.record(), tenant: LOCAL });
  refused(() => r.verify(m.token, T0), 'wrong_tenant');
});

test('a narrowed token never widens', () => {
  const k = key();
  const r = ringOf(k);
  const parent = k.mint({ principal: 'ada', caps: 'dev/=read,post,claim', ttl: 600, ext: { attempt: 'a-1' } }, T0);
  const pv = r.verify(parent.token, T0);

  // From a token (verified by the key itself) or from a Verified.
  const child = k.narrow(parent.token, { caps: '*=all', profile: 'fx', ttl: 3600 }, T0 + 10);
  const cv = r.verify(child.token, T0 + 10);
  assert.deepEqual(cv.caps, parseCapabilities('dev/=read,post,claim'), 'asked for everything, got the parent\'s');
  assert.equal(cv.claims.exp, T0 + 600, 'expires with its parent');
  assert.deepEqual(cv.claims.ext, pv.claims.ext);
  assert.equal(cv.actor, 'fx via ada');

  const gc = k.narrow(cv, { caps: 'dev/a/=read,manage', ttl: 60 }, T0 + 20);
  const gv = r.verify(gc.token, T0 + 20);
  assert.deepEqual(gv.caps, { 'dev/a/': 'read' });
  assert.equal(gv.claims.prf, 'fx', 'the profile stays');
  assert.equal(gv.claims.exp, T0 + 80);
  assert.ok(capabilitiesWithin(gv.caps, cv.caps) && capabilitiesWithin(cv.caps, pv.caps));
  assert.deepEqual(k.narrow(pv, { ttl: 60 }, T0).claims.cap, pv.caps, 'no caps asked for: the parent\'s');

  refused(() => k.narrow(cv, { profile: 'other', ttl: 60 }, T0), 'profile_change');
  assert.equal(k.narrow(cv, { profile: 'fx', ttl: 60 }, T0).claims.prf, 'fx', 'its own profile again is no change');
  refused(() => k.narrow(pv, { caps: 'ops/=read', ttl: 60 }, T0), 'no_capabilities');
  refused(() => k.narrow(pv, { ttl: 60 }, T0 + 600), 'expired');
  refused(() => k.narrow(parent.token, { ttl: 60 }, T0 + 10_000), 'expired');
  const other = key(allScope(), 'k9', 9);
  assert.throws(() => other.narrow(pv, { ttl: 60 }, T0), TokenError, 'only its own key narrows a token');
  refused(() => other.narrow(parent.token, { ttl: 60 }, T0), 'unknown_key');
  // A Verified built by hand, wider than the key: the child is still within the key's scope.
  const small = key(scope('dev/=read'));
  const forged = { ...ringOf(small).verify(small.mint({ principal: 'ada', ttl: 60 }, T0).token, T0), caps: { '*': 'all' } };
  assert.deepEqual(small.narrow(forged, { ttl: 60 }, T0).claims.cap, { 'dev/': 'read' });
  // A parent that allows less than it says (its key's record narrower than its claims): the child gets what it allows.
  const narrowRing = new Keyring();
  narrowRing.add({ ...k.record(), scope: scope('dev/a/=read') });
  const bounded = k.narrow(narrowRing.verify(parent.token, T0), { ttl: 60 }, T0);
  assert.deepEqual(bounded.claims.cap, { 'dev/a/': 'read' });
});

test('intersection allows exactly what both allow, as mascc-identity computes it', () => {
  const maps = ['*=all', '', 'dev/=read,post;*=read', 'dev/a/=all;ops=read', 'dev=post,label;dev/b=claim', 'direct/=read,post;dev/a=read', '*=read,claim;ops/=manage'];
  const channels = ['dev', 'dev/a', 'dev/a/x', 'dev/b', 'ops', 'ops/deploy', 'direct/ada+bob', 'x'];
  for (const a of maps) {
    for (const b of maps) {
      const i = intersectCapabilities(a, b);
      for (const c of channels) {
        for (const v of VERBS) assert.equal(capabilitiesAllow(i, c, v), capabilitiesAllow(a, c, v) && capabilitiesAllow(b, c, v), `(${a}) ∩ (${b}) on ${c} ${v}`);
      }
      assert.ok(capabilitiesWithin(i, a) && capabilitiesWithin(i, b));
      assert.deepEqual(i, intersectCapabilities(b, a));
    }
  }
  assert.deepEqual(intersectCapabilities('dev/=read,post;*=read', '*=all'), { '*': 'read', 'dev/': 'post' }, "simplified: dev/'s read is in *'s");
  assert.deepEqual(parseCapabilities('dev/=read, post; *=read; dev/a=claim'), { '*': 'read', 'dev/': 'read,post', 'dev/a': 'claim' });
  assert.ok(capabilitiesWithin('dev/a=read,post', 'dev/=read;dev/a/=post'));
  assert.ok(!capabilitiesWithin('dev/=read', 'dev/a/=read'));
  for (const bad of ['dev', 'dev/=fly', '/dev=read', 'dev//=read', '**=read']) assert.throws(() => parseCapabilities(bad), TokenError, bad);
  const c: Capabilities = { '*': 'read,claim', 'ops/': 'manage' };
  assert.ok(capabilitiesAllow(c, 'ops/deploy', 'manage') && !capabilitiesAllow(c, 'dev', 'manage'));
});

test('key files: a saved key loads again and mints tokens its record verifies; the keys file takes a host system\'s key', () => {
  const dir = fs.mkdtempSync(path.join(tmp, 'keys-'));
  const demo = { org: 'local', project: 'demo' };
  const k = SigningKey.generate(demo);
  assert.match(k.id, /^[0-9a-f]{16}$/);
  assert.deepEqual(k.scope, allScope());
  const file = path.join(dir, 'signing-key.json');
  k.save(file);
  assert.equal(fs.statSync(file).mode & 0o777, 0o600);
  const text = fs.readFileSync(file, 'utf8');
  assert.deepEqual(Object.keys(JSON.parse(text)), ['id', 'tenant', 'scope', 'seed'], 'the form mascc board serve --key-init writes');
  assert.match(text, /^\{\n {2}"id": "[0-9a-f]{16}",\n {2}"tenant": \{\n {4}"org": "local",/);
  assert.ok(!JSON.stringify(k).includes(k.seed().toString('base64url')), 'JSON.stringify does not show the secret');
  const again = SigningKey.load(file);
  assert.deepEqual(again.record(), k.record());

  const keys = path.join(dir, 'keys.json');
  addKey(keys, k.record());
  const host = SigningKey.generate(demo, { caps: parseCapabilities('team/alpha/=read,post'), principals: ['service:relay', 'person:ada'], max_ttl: 3600 });
  addKey(keys, host.record());
  addKey(keys, host.record());
  assert.equal(fs.statSync(keys).mode & 0o777, 0o600);
  const records = readKeys(keys);
  assert.deepEqual(records.map((x) => x.id), [k.id, host.id], 'one record per key id');
  assert.deepEqual(records[1]!.scope.principals, ['person:ada', 'service:relay'], 'principals in their order: persons, then services');
  const ring = Keyring.load(keys);
  assert.equal(ring.verify(again.mint({ principal: 'ada', ttl: 60 }).token).actor, 'ada');
  assert.deepEqual(ring.verify(host.mint({ principal: 'service:relay', profile: 'fx', ttl: 60 }).token).caps, { 'team/alpha/': 'read,post' });

  // Private files only, as mascc reads them.
  fs.chmodSync(file, 0o644);
  assert.throws(() => SigningKey.load(file), /chmod 600/);
  fs.chmodSync(keys, 0o640);
  assert.throws(() => Keyring.load(keys), /chmod 600/);
  // A broken seed.
  fs.writeFileSync(path.join(dir, 'bad.json'), JSON.stringify({ ...JSON.parse(text), seed: 'AAAA' }), { mode: 0o600 });
  assert.throws(() => SigningKey.load(path.join(dir, 'bad.json')), (e: unknown) => e instanceof TokenError && e.code === 'bad_key');
});
