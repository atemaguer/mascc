// Project keys and the short-lived tokens they mint (spec/board.md §9.6), in process: what `mascc board token` does,
// for a host system (a web app, a relay) that holds a project's key and mints a token per person or agent run. The
// tokens and the key files are mascc-identity's, byte for byte (crates/shared/identity/src/token.rs): a token minted
// here is accepted by `mascc board serve --listen`, and one minted by mascc verifies here.
//
//   import { SigningKey, Keyring } from 'mascc/board';
//   const key = SigningKey.load('/srv/board/signing-key.json');
//   const { token } = key.mint({ principal: 'ada', profile: 'fx', caps: 'dev/=read,post', ttl: 3600 });
//   const child = key.narrow(token, { caps: 'dev/a/=read', ttl: 600 });   // never more than its parent
//   const sandbox = key.mint({ principal: 'ada', boards: ['wb-7'], ttl: 600 }); // for the board wb-7 only
//
// Signatures are Ed25519, by node:crypto (Node and Bun alike); nothing else is needed. A token is
// `mascc1.<key id>.<claims>.<signature>`: the claims as JSON and the signature over everything before the last `.`,
// both base64url without padding.

import crypto from 'node:crypto';
import fs from 'node:fs';

/** The prefix of every token, naming its version. */
export const TOKEN_PREFIX = 'mascc1';
/** The longest token accepted or minted, in bytes. */
export const MAX_TOKEN = 4096;
/** The default allowance for clock skew between minter and verifier, in seconds. */
export const DEFAULT_SKEW = 30;
/** The default longest lifetime of a key's tokens, in seconds (12 hours). */
export const DEFAULT_MAX_TTL = 12 * 3600;
/** The most `ext` entries a token carries, and the longest key and value (in bytes). */
export const MAX_EXT = 16;
export const MAX_EXT_LEN = 256;

/** Seconds since the Unix epoch, by this machine's clock. */
export function now(): number {
  return Math.floor(Date.now() / 1000);
}

// ---------------------------------------------------------------- types (the JSON forms, as mascc-identity writes them)

/** What a capability or a grant allows on a channel (§9.3). */
export type Verb = 'read' | 'post' | 'label' | 'claim' | 'assign' | 'sync' | 'manage';
export const VERBS: readonly Verb[] = ['read', 'post', 'label', 'claim', 'assign', 'sync', 'manage'];

/**
 * A capability map: channel pattern (`dev/reviews`, `dev/` for the subtree, `*`) → verbs (`read,post`, `all`). The
 * form of a token's `cap` and a key's `scope.caps`. Where a map is taken, its CLI form is taken too:
 * `dev/=read,post;*=read`.
 */
export type Capabilities = Record<string, string>;

/** A project of an organisation: what every key and token belongs to. A local server's is `{ org: 'local', project }`. */
export interface Tenant {
  org: string;
  project: string;
}

/** What a key may mint: the ceiling of every token it signs. */
export interface KeyScope {
  /** The capabilities a token of this key can have at most. */
  caps: Capabilities;
  /** The principals (`person:ada`, `service:ci`) it may mint for; absent: any principal of its tenant. */
  principals?: string[];
  /** The longest lifetime of its tokens, in seconds. */
  max_ttl: number;
}

/** The public part of a key: what a verifier holds (an entry of the server's `keys.json`). */
export interface KeyRecord {
  id: string;
  tenant: Tenant;
  /** The Ed25519 public key, base64url. */
  public: string;
  scope: KeyScope;
}

/** What a token says, as signed. */
export interface Claims {
  v: 1;
  /** The tenant. */
  t: Tenant;
  /** The principal: `person:<name>` or `service:<name>`. */
  sub: string;
  /** The profile, if any. */
  prf?: string;
  /** Issued at and expires at, seconds since the epoch. */
  iat: number;
  exp: number;
  cap: Capabilities;
  /** The boards of the project it may be used on, by their bytes; absent: every board. Never empty. */
  brd?: string[];
  /** The token's own random id. */
  jti: string;
  ext?: Record<string, string>;
}

/** What to mint. */
export interface TokenRequest {
  /** `person:<name>`, `service:<name>`, or a bare name for a person. */
  principal: string;
  profile?: string;
  /** Absent: every capability (`*=all`), so the key's. */
  caps?: Capabilities | string;
  /** The lifetime, in seconds (at least 1, at most the key's `max_ttl`). */
  ttl: number;
  /**
   * The boards of the project it is for (`wb-7`); absent: every board. The server refuses it on any other board,
   * `forbidden` reason `board`.
   */
  boards?: string[];
  /** A host system's own identities for the holder (an attempt id, a session), carried as given. */
  ext?: Record<string, string>;
}

/** How to narrow a token. */
export interface NarrowRequest {
  /** What the child may do at most: intersected with the parent's. Absent: the parent's. */
  caps?: Capabilities | string;
  /** A profile for a parent that has none; a parent's profile cannot be changed. */
  profile?: string;
  /** The boards the child is for at most: intersected with the parent's (a parent with none takes these). Absent: the parent's. */
  boards?: string[];
  /** The lifetime, in seconds; the child never outlives its parent. */
  ttl: number;
}

/** A minted token and what it says. */
export interface Minted {
  token: string;
  claims: Claims;
  /** `claims.exp`. */
  expiresAt: number;
}

/** A token that passed verification. */
export interface Verified {
  /** The key that signed it. */
  key: string;
  /** What it says, as signed. */
  claims: Claims;
  /** What it allows: its capabilities intersected with its key's. */
  caps: Capabilities;
  /** Its key's capabilities. */
  keyCaps: Capabilities;
  /** `ada`, or `fx via ada` under a profile. */
  actor: string;
}

export type TokenErrorCode =
  | 'malformed' | 'too_long' | 'unknown_key' | 'bad_signature' | 'expired' | 'not_yet_valid' | 'wrong_tenant' | 'principal_not_allowed'
  | 'lifetime_too_long' | 'no_capabilities' | 'no_boards' | 'profile_change' | 'bad_key' | 'random';

/** Why a token was refused or not minted; `code` is mascc-identity's (`TokenError::code`). */
export class TokenError extends Error {
  constructor(readonly code: TokenErrorCode, message: string) {
    super(message);
    this.name = 'TokenError';
  }
}

const malformed = (m: string) => new TokenError('malformed', `not a valid token: ${m}`);

// ---------------------------------------------------------------- names, channels, patterns

const NAME_CHAR = /^[A-Za-z0-9._+@-]+$/;

/** A name (organisation, project, principal, profile, key id): 1 to 128 bytes of ASCII letters, digits, `. _ - + @`. */
function nameOk(s: unknown): s is string {
  return typeof s === 'string' && s.length > 0 && s.length <= 128 && NAME_CHAR.test(s) && s !== '.' && s !== '..';
}

function checkName(what: string, s: unknown): string {
  if (!nameOk(s)) throw malformed(`${JSON.stringify(s)} is not a valid ${what} (1 to 128 of ASCII letters, digits and . _ - + @)`);
  return s;
}

const BOARD_NAME = /^[a-z0-9][a-z0-9._-]*$/;

/** A board's name (spec/board.md §2.1): a channel segment, `[a-z0-9][a-z0-9._-]*`, of at most 64 bytes. */
function checkBoard(s: unknown): string {
  if (typeof s !== 'string' || s.length > 64 || !BOARD_NAME.test(s)) throw malformed(`${JSON.stringify(s)} is not a board's name ([a-z0-9][a-z0-9._-]*, at most 64 bytes)`);
  return s;
}

/** Board names, without repeats, by their bytes (ASCII, so by code unit). */
function boardSet(names: Iterable<unknown>): string[] {
  return [...new Set([...names].map(checkBoard))].sort(cmp);
}

/** Whether a token (its claims, or what verified) may be used on the board `name`: unless it names other boards only. */
export function tokenAllowsBoard(token: Claims | Verified, name: string): boolean {
  const brd = 'claims' in token ? token.claims.brd : token.brd;
  return brd === undefined || brd.includes(name);
}

function pathOk(s: string): boolean {
  if (s.length === 0 || s.length > 256) return false;
  const segs = s.split('/');
  return segs.length <= 16 && segs.every((g) => NAME_CHAR.test(g) && g !== '.' && g !== '..');
}

/** `person:ada`, `service:ci`; a bare name is a person. */
function principalOf(s: string, bare: boolean): string {
  const i = s.indexOf(':');
  if (i < 0) {
    if (bare && nameOk(s)) return `person:${s}`;
    throw malformed(`${JSON.stringify(s)}: a principal is written person:<name> or service:<name>`);
  }
  const kind = s.slice(0, i);
  if (kind !== 'person' && kind !== 'service') throw malformed(`${JSON.stringify(s)}: the kind of a principal is person or service`);
  checkName('principal name', s.slice(i + 1));
  return s;
}

/** Principals in mascc-identity's order: persons first, then by name. */
function principalOrder(a: string, b: string): number {
  return cmp(a.startsWith('service:') ? 1 : 0, b.startsWith('service:') ? 1 : 0) || cmp(a.slice(a.indexOf(':') + 1), b.slice(b.indexOf(':') + 1));
}

function cmp<T extends string | number>(a: T, b: T): number {
  return a < b ? -1 : a > b ? 1 : 0;
}

/** A channel pattern: `*` (0), a subtree `dev/` (1), an exact channel `dev` (2). */
interface Pattern {
  kind: 0 | 1 | 2;
  ch: string;
}

function parsePattern(s: string): Pattern {
  if (s === '*') return { kind: 0, ch: '' };
  if (s.endsWith('/') && pathOk(s.slice(0, -1))) return { kind: 1, ch: s.slice(0, -1) };
  if (!s.endsWith('/') && pathOk(s)) return { kind: 2, ch: s };
  throw malformed(`${JSON.stringify(s)} is not a channel pattern (a channel, a channel followed by /, or *)`);
}

const patternText = (p: Pattern) => (p.kind === 0 ? '*' : p.kind === 1 ? `${p.ch}/` : p.ch);
const within = (c: string, root: string) => c === root || (c.length > root.length && c.startsWith(root) && c[root.length] === '/');

/** Whether every channel `q` matches, `p` matches too. */
function contains(p: Pattern, q: Pattern): boolean {
  if (p.kind === 0) return true;
  if (q.kind === 0) return false;
  if (p.kind === 1) return within(q.ch, p.ch);
  return q.kind === 2 && p.ch === q.ch;
}

function matches(p: Pattern, channel: string): boolean {
  return p.kind === 0 || (p.kind === 1 ? within(channel, p.ch) : p.ch === channel);
}

// ---------------------------------------------------------------- verbs and capability maps

const ALL_VERBS = (1 << VERBS.length) - 1;

function parseVerbs(s: string): number {
  const t = s.trim();
  if (t === 'all') return ALL_VERBS;
  let out = 0;
  for (const name of t.split(',').map((n) => n.trim()).filter((n) => n.length > 0)) {
    const i = VERBS.indexOf(name as Verb);
    if (i < 0) throw malformed(`${JSON.stringify(name)} is not a verb (${VERBS.join(', ')})`);
    out |= 1 << i;
  }
  return out;
}

function verbsText(bits: number): string {
  return bits === ALL_VERBS ? 'all' : VERBS.filter((_, i) => bits & (1 << i)).join(',');
}

/** A capability map as entries, in mascc-identity's order (`*`, then subtrees, then exact channels, each by name). */
class Caps {
  private readonly m = new Map<string, { p: Pattern; v: number }>();

  /** The map as signed or stored: entries kept as they are (an empty one too). */
  static of(c: Capabilities | string): Caps {
    if (typeof c === 'string') return Caps.parse(c);
    if (c === null || typeof c !== 'object' || Array.isArray(c)) throw malformed('a capability map is an object of pattern → verbs');
    const out = new Caps();
    for (const [p, v] of Object.entries(c)) {
      if (typeof v !== 'string') throw malformed(`the verbs of ${JSON.stringify(p)} are a string`);
      out.m.set(p, { p: parsePattern(p), v: parseVerbs(v) });
    }
    return out;
  }

  /** `pattern=verbs` pairs separated by `;` (`dev/=read,post;*=read`). */
  static parse(s: string): Caps {
    const out = new Caps();
    for (const part of s.split(';').map((x) => x.trim()).filter((x) => x.length > 0)) {
      const i = part.indexOf('=');
      if (i < 0) throw malformed(`${JSON.stringify(part)}: a capability is <pattern>=<verbs>`);
      out.add(parsePattern(part.slice(0, i).trim()), parseVerbs(part.slice(i + 1)));
    }
    return out;
  }

  add(p: Pattern, v: number): void {
    if (v === 0) return;
    const k = patternText(p);
    const e = this.m.get(k);
    this.m.set(k, { p, v: (e?.v ?? 0) | v });
  }

  entries(): { p: Pattern; v: number }[] {
    return [...this.m.values()].sort((a, b) => cmp(a.p.kind, b.p.kind) || cmp(a.p.ch, b.p.ch));
  }

  isEmpty(): boolean {
    return this.m.size === 0;
  }

  /** What both allow, and nothing else (patterns nest, so each pair meets in the narrower one), simplified. */
  intersect(o: Caps): Caps {
    const out = new Caps();
    for (const a of this.m.values()) {
      for (const b of o.m.values()) {
        const r = contains(a.p, b.p) ? b.p : contains(b.p, a.p) ? a.p : null;
        if (r) out.add(r, a.v & b.v);
      }
    }
    // Each entry's verbs less those a broader entry already gives.
    const simple = new Caps();
    for (const [k, e] of out.m) {
      let broader = 0;
      for (const [k2, f] of out.m) if (k2 !== k && contains(f.p, e.p)) broader |= f.v;
      simple.add(e.p, e.v & ~broader);
    }
    return simple;
  }

  verbsOn(channel: string): number {
    let v = 0;
    for (const e of this.m.values()) if (matches(e.p, channel)) v |= e.v;
    return v;
  }

  isWithin(o: Caps): boolean {
    return [...this.m.values()].every((e) => {
      let covering = 0;
      for (const f of o.m.values()) if (contains(f.p, e.p)) covering |= f.v;
      return (e.v & ~covering) === 0;
    });
  }

  /** The JSON form, in order (for a TypeScript object; JSON text is written by `json`, which keeps the order). */
  toObject(): Capabilities {
    const o: Capabilities = {};
    for (const e of this.entries()) o[patternText(e.p)] = verbsText(e.v);
    return o;
  }

  ordered(): Obj {
    return new Obj(this.entries().map((e) => [patternText(e.p), verbsText(e.v)]));
  }

  toString(): string {
    return this.entries().map((e) => `${patternText(e.p)}=${verbsText(e.v)}`).join(';');
  }
}

/** Parse a capability map's CLI form (`dev/=read,post;*=read`) into its JSON form. */
export function parseCapabilities(s: string): Capabilities {
  return Caps.parse(s).toObject();
}

/** What both maps allow, and nothing else. */
export function intersectCapabilities(a: Capabilities | string, b: Capabilities | string): Capabilities {
  return Caps.of(a).intersect(Caps.of(b)).toObject();
}

/** Whether `a` allows nothing `b` does not. */
export function capabilitiesWithin(a: Capabilities | string, b: Capabilities | string): boolean {
  return Caps.of(a).isWithin(Caps.of(b));
}

/** Whether a map allows a verb on a channel. */
export function capabilitiesAllow(caps: Capabilities | string, channel: string, verb: Verb): boolean {
  const i = VERBS.indexOf(verb);
  if (i < 0) throw malformed(`${JSON.stringify(verb)} is not a verb`);
  return (Caps.of(caps).verbsOn(channel) & (1 << i)) !== 0;
}

// ---------------------------------------------------------------- JSON with mascc-identity's field order

/** An object whose keys are written in this order (a JavaScript object puts integer-like keys first). */
class Obj {
  constructor(readonly entries: [string, unknown][]) {}
}

/** JSON text as serde_json writes it: compact, or pretty with two spaces. */
function json(v: unknown, pretty = false, indent = ''): string {
  if (v instanceof Obj || Array.isArray(v)) {
    const items = v instanceof Obj ? v.entries.map(([k, x]) => [JSON.stringify(k), x] as const) : v.map((x) => [null, x] as const);
    const [open, close] = v instanceof Obj ? ['{', '}'] : ['[', ']'];
    if (items.length === 0) return open + close;
    const inner = indent + '  ';
    const parts = items.map(([k, x]) => (k === null ? '' : k + (pretty ? ': ' : ':')) + json(x, pretty, inner));
    return pretty ? `${open}\n${inner}${parts.join(`,\n${inner}`)}\n${indent}${close}` : open + parts.join(',') + close;
  }
  return JSON.stringify(v);
}

const tenantJson = (t: Tenant) => new Obj([['org', t.org], ['project', t.project]]);
const sortedMap = (m: Record<string, string>) => new Obj(Object.entries(m).sort(([a], [b]) => cmp(Buffer.from(a).toString('latin1'), Buffer.from(b).toString('latin1'))));

function scopeJson(s: KeyScope): Obj {
  const e: [string, unknown][] = [['caps', Caps.of(s.caps).ordered()]];
  if (s.principals) e.push(['principals', [...s.principals]]);
  e.push(['max_ttl', s.max_ttl]);
  return new Obj(e);
}

function claimsJson(c: Claims): string {
  const e: [string, unknown][] = [['v', c.v], ['t', tenantJson(c.t)], ['sub', c.sub]];
  if (c.prf !== undefined) e.push(['prf', c.prf]);
  e.push(['iat', c.iat], ['exp', c.exp], ['cap', Caps.of(c.cap).ordered()]);
  if (c.brd !== undefined) e.push(['brd', [...c.brd]]);
  e.push(['jti', c.jti]);
  if (c.ext && Object.keys(c.ext).length > 0) e.push(['ext', sortedMap(c.ext)]);
  return json(new Obj(e));
}

// ---------------------------------------------------------------- base64url, checks

/** Base64url without padding, strictly: the canonical text of its bytes and nothing else. */
function unb64(s: string): Buffer | null {
  if (!/^[A-Za-z0-9_-]*$/.test(s) || s.length % 4 === 1) return null;
  const b = Buffer.from(s, 'base64url');
  return b.toString('base64url') === s ? b : null;
}

const uint = (n: unknown): n is number => typeof n === 'number' && Number.isSafeInteger(n) && n >= 0;

function checkTenant(t: unknown): Tenant {
  if (t === null || typeof t !== 'object' || Array.isArray(t)) throw malformed('a tenant is { org, project }');
  const { org, project } = t as Record<string, unknown>;
  return { org: checkName('organisation', org), project: checkName('project', project) };
}

function checkExt(ext: Record<string, string>): void {
  const entries = Object.entries(ext);
  if (entries.length > MAX_EXT || entries.some(([k, v]) => typeof v !== 'string' || k.length === 0 || Buffer.byteLength(k) > MAX_EXT_LEN || Buffer.byteLength(v) > MAX_EXT_LEN)) {
    throw malformed(`ext has at most ${MAX_EXT} entries, keys of 1 to ${MAX_EXT_LEN} bytes and values of at most ${MAX_EXT_LEN}`);
  }
}

function checkScope(s: unknown): KeyScope {
  if (s === null || typeof s !== 'object' || Array.isArray(s)) throw malformed('a key scope is { caps, principals?, max_ttl }');
  const { caps, principals, max_ttl } = s as Record<string, unknown>;
  if (!uint(max_ttl)) throw malformed('a key scope\'s max_ttl is a number of seconds');
  const out: KeyScope = { caps: Caps.of(caps as Capabilities).toObject(), max_ttl };
  if (principals !== undefined && principals !== null) {
    if (!Array.isArray(principals)) throw malformed('a key scope\'s principals are a list');
    out.principals = [...new Set(principals.map((p) => principalOf(String(p), false)))].sort(principalOrder);
  }
  return out;
}

function checkRecord(r: unknown): KeyRecord {
  if (r === null || typeof r !== 'object' || Array.isArray(r)) throw malformed('a key record is { id, tenant, public, scope }');
  const x = r as Record<string, unknown>;
  if (typeof x.public !== 'string') throw new TokenError('bad_key', 'not a valid Ed25519 key');
  return { id: checkName('key id', x.id), tenant: checkTenant(x.tenant), public: x.public, scope: checkScope(x.scope) };
}

function checkTime(at: number): void {
  if (!uint(at)) throw new RangeError(`a time is whole seconds since the epoch, not ${at}`);
}

const mayMintFor = (s: KeyScope, p: string) => s.principals === undefined || s.principals.includes(p);
const sameTenant = (a: Tenant, b: Tenant) => a.org === b.org && a.project === b.project;
const actorOf = (c: Claims) => {
  const name = c.sub.slice(c.sub.indexOf(':') + 1);
  return c.prf ? `${c.prf} via ${name}` : name;
};

/** Claims with their fields in the order they are signed in (`prf`, `brd` and `ext` only when there are). */
function makeClaims(t: Tenant, sub: string, prf: string | undefined, iat: number, exp: number, cap: Caps, brd: string[] | undefined, jti: string, ext: Record<string, string> | undefined): Claims {
  const tenant = { org: t.org, project: t.project };
  const c: Claims = prf === undefined ? { v: 1, t: tenant, sub, iat, exp, cap: cap.toObject() } as Claims : { v: 1, t: tenant, sub, prf, iat, exp, cap: cap.toObject() } as Claims;
  if (brd !== undefined) c.brd = [...brd];
  c.jti = jti;
  if (ext && Object.keys(ext).length > 0) c.ext = { ...ext };
  return c;
}

const CLAIM_FIELDS = new Set(['v', 't', 'sub', 'prf', 'iat', 'exp', 'cap', 'brd', 'jti', 'ext']);

/** The claims of a token's signed body, checked as mascc-identity reads them (no unknown field). */
function parseClaims(bytes: Buffer): Claims {
  let raw: unknown;
  try {
    raw = JSON.parse(bytes.toString('utf8'));
  } catch (e) {
    throw malformed(`the claims: ${(e as Error).message}`);
  }
  if (raw === null || typeof raw !== 'object' || Array.isArray(raw)) throw malformed('the claims are not an object');
  const x = raw as Record<string, unknown>;
  for (const k of Object.keys(x)) if (!CLAIM_FIELDS.has(k)) throw malformed(`the claims: unknown field ${JSON.stringify(k)}`);
  for (const k of ['v', 't', 'sub', 'iat', 'exp', 'cap', 'jti']) if (!(k in x)) throw malformed(`the claims: missing field ${JSON.stringify(k)}`);
  if (!uint(x.v)) throw malformed('the claims: v is a number');
  if (x.v !== 1) throw malformed('unknown claims version');
  if (!uint(x.iat) || !uint(x.exp)) throw malformed('the claims: iat and exp are seconds since the epoch');
  if (typeof x.jti !== 'string') throw malformed('the claims: jti is a string');
  if (typeof x.sub !== 'string') throw malformed('the claims: sub is a string');
  let ext: Record<string, string> | undefined;
  if (x.ext !== undefined) {
    if (x.ext === null || typeof x.ext !== 'object' || Array.isArray(x.ext)) throw malformed('the claims: ext is an object of strings');
    ext = x.ext as Record<string, string>;
    for (const v of Object.values(ext)) if (typeof v !== 'string') throw malformed('the claims: ext is an object of strings');
  }
  let brd: string[] | undefined;
  if (x.brd !== undefined && x.brd !== null) {
    if (!Array.isArray(x.brd)) throw malformed('the claims: brd is a list of board names');
    if (x.brd.length === 0) throw malformed('brd names at least one board');
    brd = boardSet(x.brd);
  }
  const prf = x.prf === undefined || x.prf === null ? undefined : checkName('profile', x.prf);
  return makeClaims(checkTenant(x.t), principalOf(x.sub, false), prf, x.iat, x.exp, Caps.of(x.cap as Capabilities), brd, x.jti, ext);
}

// ---------------------------------------------------------------- keys

const PKCS8_ED25519 = Buffer.from('302e020100300506032b657004220420', 'hex');

function privateKey(seed: Buffer): crypto.KeyObject {
  try {
    return crypto.createPrivateKey({ key: Buffer.concat([PKCS8_ED25519, seed]), format: 'der', type: 'pkcs8' });
  } catch {
    throw new TokenError('bad_key', 'not a valid Ed25519 key');
  }
}

function publicKey(b64: string): crypto.KeyObject {
  const raw = unb64(b64);
  if (!raw || raw.length !== 32) throw new TokenError('bad_key', 'not a valid Ed25519 key');
  try {
    return crypto.createPublicKey({ key: { kty: 'OKP', crv: 'Ed25519', x: b64 }, format: 'jwk' });
  } catch {
    throw new TokenError('bad_key', 'not a valid Ed25519 key');
  }
}

function random(n: number): Buffer {
  try {
    return crypto.randomBytes(n);
  } catch {
    throw new TokenError('random', "the system's random source failed");
  }
}

/** Write a file only its owner may read, in one step (a temporary file renamed over it). */
function writePrivate(path: string, text: string): void {
  const tmp = `${path}.tmp${process.pid}`;
  fs.writeFileSync(tmp, text, { mode: 0o600 });
  fs.chmodSync(tmp, 0o600);
  fs.renameSync(tmp, path);
}

/** Read a file that must be private to its owner (mode 0600), as mascc does. */
function readPrivate(path: string): string {
  const st = fs.statSync(path);
  if (process.platform !== 'win32' && (st.mode & 0o077) !== 0) throw new Error(`${path}: must be private to its owner (chmod 600)`);
  return fs.readFileSync(path, 'utf8');
}

/** The scope of a project's own key: every capability, for any principal, tokens of at most 12 hours. */
export function allScope(): KeyScope {
  return { caps: { '*': 'all' }, max_ttl: DEFAULT_MAX_TTL };
}

/**
 * A project's signing key (or a host system's, whose public part the board holds). Its seed is the secret: keep it
 * server-side, never in a browser or a sandbox.
 */
export class SigningKey {
  readonly id: string;
  readonly tenant: Tenant;
  readonly scope: KeyScope;
  readonly #seed: Buffer;
  readonly #key: crypto.KeyObject;
  readonly #public: string;

  private constructor(id: string, tenant: Tenant, scope: KeyScope, seed: Buffer) {
    this.id = checkName('key id', id);
    this.tenant = checkTenant(tenant);
    this.scope = checkScope(scope);
    if (seed.length !== 32) throw new TokenError('bad_key', 'not a valid Ed25519 key: the seed is 32 bytes');
    this.#seed = Buffer.from(seed);
    this.#key = privateKey(this.#seed);
    this.#public = crypto.createPublicKey(this.#key).export({ format: 'jwk' }).x as string;
  }

  /** A new key with a random seed and a random id (16 hex digits). `scope` defaults to every capability. */
  static generate(tenant: Tenant, scope: KeyScope = allScope()): SigningKey {
    return new SigningKey(random(8).toString('hex'), tenant, scope, random(32));
  }

  /** The key of a stored seed (32 bytes, or their base64url). */
  static fromSeed(id: string, tenant: Tenant, scope: KeyScope, seed: Uint8Array | string): SigningKey {
    const b = typeof seed === 'string' ? unb64(seed) : Buffer.from(seed);
    if (!b || b.length !== 32) throw new TokenError('bad_key', 'the seed is not 32 bytes of base64url');
    return new SigningKey(id, tenant, scope, b);
  }

  /**
   * The key of a key file: `signing-key.json` in the project's directory (`mascc board serve --key-init` makes it),
   * or one `save` wrote. The file must be private to its owner (mode 0600).
   */
  static load(path: string): SigningKey {
    const text = readPrivate(path);
    try {
      const s = JSON.parse(text) as Record<string, unknown>;
      if (typeof s.seed !== 'string') throw new TokenError('bad_key', 'the seed is not 32 bytes of base64url');
      return SigningKey.fromSeed(s.id as string, s.tenant as Tenant, s.scope as KeyScope, s.seed);
    } catch (e) {
      throw e instanceof TokenError ? new TokenError(e.code, `${path}: ${e.message}`) : new Error(`${path}: ${(e as Error).message}`);
    }
  }

  /** Write the key file (mode 0600), in the form `load` and mascc read. */
  save(path: string): void {
    const stored = new Obj([['id', this.id], ['tenant', tenantJson(this.tenant)], ['scope', scopeJson(this.scope)], ['seed', this.#seed.toString('base64url')]]);
    writePrivate(path, json(stored, true));
  }

  /** The secret seed, for storing the key elsewhere. */
  seed(): Buffer {
    return Buffer.from(this.#seed);
  }

  /** The public part, for a verifier's keys (`addKey`, `Keyring.add`). */
  record(): KeyRecord {
    return { id: this.id, tenant: { ...this.tenant }, public: this.#public, scope: structuredClone(this.scope) };
  }

  /**
   * Mint a token at `at` (seconds since the epoch; default now). Its capabilities are the request's intersected with
   * the key's; a principal the key may not mint for, a lifetime over the key's limit, or nothing left is a TokenError.
   */
  mint(req: TokenRequest, at: number = now()): Minted {
    checkTime(at);
    const principal = principalOf(req.principal, true);
    if (!mayMintFor(this.scope, principal)) throw new TokenError('principal_not_allowed', `the key may not mint tokens for ${principal}`);
    if (!uint(req.ttl) || req.ttl === 0) throw malformed("a token's lifetime is a whole number of seconds, at least one");
    if (req.ttl > this.scope.max_ttl) throw new TokenError('lifetime_too_long', `a lifetime of ${req.ttl} s is longer than the key's ${this.scope.max_ttl} s`);
    const ext = req.ext ?? {};
    checkExt(ext);
    const caps = Caps.of(req.caps ?? { '*': 'all' }).intersect(Caps.of(this.scope.caps));
    if (caps.isEmpty()) throw noCaps();
    const brd = req.boards === undefined ? undefined : boardSet(req.boards);
    if (brd !== undefined && brd.length === 0) throw noBoards();
    const prf = req.profile === undefined ? undefined : checkName('profile', req.profile);
    return this.sign(makeClaims(this.tenant, principal, prf, at, at + req.ttl, caps, brd, random(9).toString('base64url'), ext));
  }

  /**
   * Mint a narrower token from one of this key's (a token, verified here first, or a `Verified`): its capabilities are
   * the parent's intersected with `caps`, it expires no later than the parent, and its profile is the parent's, or,
   * if the parent had none, the one given. The principal and `ext` are the parent's. Nothing can be widened this way.
   */
  narrow(parent: string | Verified, req: NarrowRequest, at: number = now()): Minted {
    checkTime(at);
    let p: Verified;
    if (typeof parent === 'string') {
      const ring = new Keyring();
      ring.add(this.record());
      p = ring.verify(parent, at);
    } else {
      p = parent;
    }
    if (p.key !== this.id || !sameTenant(p.claims.t, this.tenant)) throw malformed('a token is narrowed by the key that signed it');
    let profile = p.claims.prf;
    if (req.profile !== undefined) {
      checkName('profile', req.profile);
      if (profile !== undefined && profile !== req.profile) throw new TokenError('profile_change', `a token of profile ${profile} cannot be narrowed to profile ${req.profile}`);
      profile = req.profile;
    }
    // Bounded by the key's own scope too: a `Verified` built by hand cannot widen what the key gives.
    const caps = Caps.of(p.caps).intersect(Caps.of(req.caps ?? { '*': 'all' })).intersect(Caps.of(this.scope.caps));
    if (caps.isEmpty()) throw noCaps();
    const asked = req.boards === undefined ? undefined : boardSet(req.boards);
    const parentBoards = p.claims.brd;
    const brd = parentBoards === undefined ? asked : asked === undefined ? [...parentBoards] : parentBoards.filter((b) => asked.includes(b));
    if (brd !== undefined && brd.length === 0) throw noBoards();
    if (!uint(req.ttl)) throw malformed("a token's lifetime is a whole number of seconds");
    const exp = Math.min(at + req.ttl, p.claims.exp);
    if (exp <= at) throw new TokenError('expired', 'the token has expired: ask its issuer for a new one');
    return this.sign(makeClaims(this.tenant, p.claims.sub, profile, at, exp, caps, brd, random(9).toString('base64url'), p.claims.ext));
  }

  /** Sign claims as they are (no check): what `mint` and `narrow` end with, and the spec's test vector. */
  sign(claims: Claims): Minted {
    const signed = `${TOKEN_PREFIX}.${this.id}.${Buffer.from(claimsJson(claims)).toString('base64url')}`;
    const token = `${signed}.${crypto.sign(null, Buffer.from(signed), this.#key).toString('base64url')}`;
    if (Buffer.byteLength(token) > MAX_TOKEN) throw new TokenError('too_long', `the token has ${Buffer.byteLength(token)} bytes, more than ${MAX_TOKEN}`);
    return { token, claims, expiresAt: claims.exp };
  }

  /** Not the seed. */
  toJSON(): { id: string; tenant: Tenant; scope: KeyScope } {
    return { id: this.id, tenant: this.tenant, scope: this.scope };
  }
}

const noCaps = () => new TokenError('no_capabilities', "the token would allow nothing: the capabilities asked for and the key's do not meet");
const noBoards = () => new TokenError('no_boards', "the token would allow no board: the boards asked for and its parent's do not meet");

// ---------------------------------------------------------------- verifying

/** The keys a verifier accepts, by id, and its allowance for clock skew. */
export class Keyring {
  readonly skew: number;
  readonly #keys = new Map<string, { record: KeyRecord; key: crypto.KeyObject | null }>();

  constructor(options: { skew?: number } = {}) {
    this.skew = options.skew ?? DEFAULT_SKEW;
  }

  /** The keys of a keys file (the server's `keys.json`: a list of key records; mode 0600). */
  static load(path: string, options: { skew?: number } = {}): Keyring {
    const ring = new Keyring(options);
    for (const r of readKeys(path)) ring.add(r);
    return ring;
  }

  add(record: KeyRecord): void {
    const r = checkRecord(record);
    this.#keys.set(r.id, { record: r, key: null });
  }

  /** Revoke a key: its tokens are refused from now on. */
  remove(id: string): KeyRecord | undefined {
    const r = this.#keys.get(id);
    this.#keys.delete(id);
    return r?.record;
  }

  get(id: string): KeyRecord | undefined {
    return this.#keys.get(id)?.record;
  }

  /** Verify a token at `at` (seconds since the epoch, this verifier's clock; default now), as the board does. */
  verify(token: string, at: number = now()): Verified {
    checkTime(at);
    if (Buffer.byteLength(token) > MAX_TOKEN) throw new TokenError('too_long', `the token has ${Buffer.byteLength(token)} bytes, more than ${MAX_TOKEN}`);
    const form = 'expected mascc1.<key>.<claims>.<signature>';
    const last = token.lastIndexOf('.');
    if (last < 0) throw malformed(form);
    const signed = token.slice(0, last);
    const parts = signed.split('.');
    if (parts.length !== 3) throw malformed(form);
    const [prefix, kid, body] = parts as [string, string, string];
    if (prefix !== TOKEN_PREFIX) throw malformed('not a mascc1 token');
    if (!nameOk(kid)) throw malformed('the key id is not valid');
    const k = this.#keys.get(kid);
    if (!k) throw new TokenError('unknown_key', `the token's key ${kid} is not one this verifier holds (unknown or revoked)`);
    const sig = unb64(token.slice(last + 1));
    if (!sig) throw malformed('the signature is not base64url');
    k.key ??= publicKey(k.record.public);
    let ok = false;
    try {
      ok = sig.length === 64 && crypto.verify(null, Buffer.from(signed), k.key, sig);
    } catch {
      ok = false;
    }
    if (!ok) throw new TokenError('bad_signature', "the token's signature does not match");
    // Only signed bytes are parsed from here on.
    const raw = unb64(body);
    if (!raw) throw malformed('the claims are not base64url');
    const claims = parseClaims(raw);
    const key = k.record;
    if (!sameTenant(claims.t, key.tenant)) throw new TokenError('wrong_tenant', "the token's tenant is not its key's");
    if (!mayMintFor(key.scope, claims.sub)) throw new TokenError('principal_not_allowed', `the key may not mint tokens for ${claims.sub}`);
    if (claims.exp <= claims.iat) throw malformed('it expires before it is issued');
    if (claims.exp - claims.iat > key.scope.max_ttl) throw new TokenError('lifetime_too_long', `a lifetime of ${claims.exp - claims.iat} s is longer than the key's ${key.scope.max_ttl} s`);
    if (claims.iat > at + this.skew) throw new TokenError('not_yet_valid', 'the token is issued in the future (check the clocks)');
    if (at >= claims.exp + this.skew) throw new TokenError('expired', 'the token has expired: ask its issuer for a new one');
    checkExt(claims.ext ?? {});
    const caps = Caps.of(claims.cap).intersect(Caps.of(key.scope.caps)).toObject();
    return { key: kid, claims, caps, keyCaps: { ...key.scope.caps }, actor: actorOf(claims) };
  }
}

// ---------------------------------------------------------------- the keys file

/** The key records of a keys file (`keys.json`: a list; must be private to its owner). */
export function readKeys(path: string): KeyRecord[] {
  const text = readPrivate(path);
  let raw: unknown;
  try {
    raw = JSON.parse(text);
  } catch (e) {
    throw new Error(`${path}: a list of public keys: ${(e as Error).message}`);
  }
  if (!Array.isArray(raw)) throw new Error(`${path}: a list of public keys`);
  return raw.map(checkRecord);
}

/**
 * Add a key's public part to a keys file (made, mode 0600, if there is none), replacing the record of the same id:
 * how a host system's own key is given to the board. `mascc board serve` reads the file again when it changes.
 */
export function addKey(path: string, record: KeyRecord): void {
  const r = checkRecord(record);
  const records = fs.existsSync(path) ? readKeys(path).filter((x) => x.id !== r.id) : [];
  records.push(r);
  writePrivate(path, json(records.map((x) => new Obj([['id', x.id], ['tenant', tenantJson(x.tenant)], ['public', x.public], ['scope', scopeJson(x.scope)]])), true));
}
