/**
 * mascc (Multi-agent System Concurrency and Coordination) for TypeScript.
 *
 * Import `mascc/board` to exchange messages and coordinate tasks without Git.
 * Import `mascc` to track shared files in Git workspaces with stig.
 *
 * @example
 * ```ts
 * import { open } from 'mascc';
 * const m = await open(repoDir);
 * const txn = await m.begin({ workspace: '/path/to/repo-wt', agent: 'writer' });
 * await txn.observe({ kind: 'read', path: 'sales.csv' });
 * const text = m.format(await txn.invalidations());
 * await m.close();
 * ```
 * @packageDocumentation
 */

import fs from 'node:fs';
import path from 'node:path';
import { Endpoint, remoteOf } from './address.js';
import { Client, CLIENT_NAME, runMascc } from './client.js';
import { MasccError, PolicyError } from './errors.js';
import type { ConnectionOptions } from './gen/mascc/v1/mascc.js';
import { Mascc } from './mascc.js';
import type { OpenOptions } from './types.js';

export { Mascc, Transaction, Workspaces, envelopeText, formatWarnings, isWorkspaceId } from './mascc.js';
export { MasccError, PolicyError, ERROR_CODES } from './errors.js';
export { EventStream, EVENT_KINDS, fromStreamEvent } from './events.js';
export type { EventKind, EventWork, EventsOptions, MasccEvent, TouchedFile } from './events.js';
export type { ErrorCode, SdkErrorCode, ProtocolErrorCode } from './errors.js';
export type * from './types.js';
export { PROTOCOLS } from './wire.js';
export type { Hello } from './wire.js';

/**
 * Open mascc for the git repository that contains `repoDir`: find its `mascc serve` (starting one if none answers,
 * unless `autoStart: false`), and open the connection with the policy options (`Open` checks them). mascc is enabled for the repository first if it
 * isn't yet (`mascc setup --no-hooks`), unless `create: false`. Close it with `close()`.
 *
 * Errors: `not-a-repository`; `not-enabled` (with `create: false`); `policy` (an invalid `policy` object);
 * `connection` (no server answers and none could be started, or the mascc program is missing).
 */
export async function open(repoDir: string, options: OpenOptions = {}): Promise<Mascc> {
  const repo = path.resolve(repoDir);
  const env = options.env ?? process.env;
  const bin = options.mascc ?? (env.MASCC_BIN || 'mascc');
  if (!fs.existsSync(repo) || !fs.statSync(repo).isDirectory()) {
    throw new MasccError('not-a-repository', `not inside a git repository: ${repoDir}`);
  }
  if (options.policy !== undefined && (options.policy === null || typeof options.policy !== 'object' || Array.isArray(options.policy))) {
    throw new PolicyError('<sdk policy>: the policy is not an object');
  }
  let remote;
  try {
    remote = remoteOf(repo, options, env);
  } catch (e) {
    throw new MasccError('connection', (e as Error).message);
  }
  if (remote) {
    // A coordinator on another machine: its repository is its own, and it is never started from here.
    const connection: ConnectionOptions = { policy: options.policy, policyFiles: options.policyFiles ?? true, client: CLIENT_NAME };
    const client = new Client({
      repo, bin, env,
      stateDir: '',
      endpoint: new Endpoint(remote, connection),
      options: connection,
      autoStart: false,
      startTimeoutMs: options.startTimeoutMs ?? 5000,
    });
    const m = new Mascc(client, options.leaseTtl === undefined ? 60 : options.leaseTtl || null, options.signals);
    try {
      await client.connection();
    } catch (e) {
      client.close();
      throw e;
    }
    return m;
  }
  const where = storePath(bin, repo, env, repoDir);
  if (!where.enabled) {
    if (options.create === false) {
      throw new MasccError('not-enabled', `mascc is not enabled for ${repo} (run \`mascc setup\`)`);
    }
    const setup = runMascc(bin, ['setup', '--no-hooks'], repo, env);
    if (setup.code !== 0) throw new MasccError('internal', `mascc setup --no-hooks failed (exit ${setup.code}): ${setup.stderr.trim()}`);
  }
  if (options.policy !== undefined && (options.policy === null || typeof options.policy !== 'object' || Array.isArray(options.policy))) {
    throw new PolicyError('<sdk policy>: the policy is not an object');
  }
  // The connection's options: checked by Open when the connection opens, and sent with every call.
  const connection: ConnectionOptions = { repo, policy: options.policy, policyFiles: options.policyFiles ?? true, client: CLIENT_NAME };
  const client = new Client({
    repo, bin, env,
    stateDir: where.dir,
    endpoint: new Endpoint({ kind: 'unix', path: where.grpcSocket }, connection),
    options: connection,
    autoStart: options.autoStart ?? true,
    startTimeoutMs: options.startTimeoutMs ?? 5000,
  });
  const m = new Mascc(client, options.leaseTtl === undefined ? 60 : options.leaseTtl || null, options.signals);
  try {
    await client.connection();
  } catch (e) {
    client.close();
    throw e;
  }
  return m;
}

/** `mascc store path --json` in the repository: the state directory, whether mascc is enabled, where the server listens. */
function storePath(bin: string, repo: string, env: NodeJS.ProcessEnv, repoDir: string): { dir: string; enabled: boolean; grpcSocket: string } {
  const r = runMascc(bin, ['store', 'path', '--json'], repo, env);
  if (r.code !== 0) {
    if (/not inside a git repository/.test(r.stderr)) throw new MasccError('not-a-repository', `not inside a git repository: ${repoDir}`);
    throw new MasccError('internal', `mascc store path --json failed (exit ${r.code}): ${r.stderr.trim()}`);
  }
  let j: Record<string, unknown>;
  try {
    j = JSON.parse(r.stdout) as Record<string, unknown>;
  } catch {
    throw new MasccError('internal', `mascc store path --json printed no JSON (is ${bin} older than this SDK?): ${r.stdout.trim()}`);
  }
  if (typeof j.dir !== 'string' || typeof j.grpcSocket !== 'string' || typeof j.enabled !== 'boolean') {
    throw new MasccError('internal', `mascc store path --json: no dir, enabled or grpcSocket (is ${bin} older than this SDK?)`);
  }
  return { dir: j.dir, enabled: j.enabled, grpcSocket: j.grpcSocket };
}

export default { open };
