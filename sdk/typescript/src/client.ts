// How this client finds `mascc serve`, starts it, and stays connected (sdk/typescript/README.md, "How it connects";
// spec/grpc.md). The calls are those of the generated stub (src/gen/mascc/v1/mascc.ts, `MasccClient`).
//
// - The address is the Endpoint's (src/address.ts): today `<state dir>/grpc.sock`. Every call carries the
//   connection's options as metadata; `Open` checks them first.
// - No server answers: start `mascc serve --exit-with <this pid>` in the repository, detached, and wait (bounded) for
//   the socket to answer `Open`. Exit 3 means another server already serves the store: that one is used. Exit 4 means
//   mascc is not enabled for the repository: code `not-enabled`.
// - A call fails without a mascc error (the transport's): if it was never sent, connect again (starting a server if
//   needed) and send it. If it was sent, it is sent once more only if it is in RETRIED; otherwise it fails with code
//   `connection` (the server may have done it). Handles are valid on any connection, so nothing is begun again; the
//   restore callbacks (the Mascc's leases) run on the new connection before anything else is sent.

import { status as Code, connectivityState as State, type ClientReadableStream, type ServiceError } from '@grpc/grpc-js';
import { spawn, spawnSync } from 'node:child_process';
import { EventEmitter } from 'node:events';
import fs from 'node:fs';
import path from 'node:path';
import type { Endpoint } from './address.js';
import { closedError, connectionError, MasccError } from './errors.js';
import * as pb from './gen/mascc/v1/mascc.js';
import type { EventsRequest, EventsResponse } from './gen/mascc/v1/events.js';
import type { Workspace } from './gen/mascc/v1/txn.js';
import { callError, toHello, type Hello } from './wire.js';

/** The unary calls, by the stub's method names: request and response. */
export interface Unary {
  open: [pb.OpenRequest, pb.OpenResponse];
  begin: [pb.BeginRequest, pb.BeginResponse];
  observe: [pb.ObserveRequest, pb.ObserveResponse];
  invalidations: [pb.InvalidationsRequest, pb.InvalidationsResponse];
  read: [pb.ReadRequest, pb.ReadResponse];
  sync: [pb.SyncRequest, pb.SyncResponse];
  validate: [pb.ValidateRequest, pb.ValidateResponse];
  prepare: [pb.PrepareRequest, pb.PrepareResponse];
  commit: [pb.CommitRequest, pb.CommitResponse];
  abort: [pb.AbortRequest, pb.AbortResponse];
  txnLease: [pb.TxnLeaseRequest, pb.TxnLeaseResponse];
  leaseGrant: [pb.LeaseGrantRequest, pb.LeaseGrantResponse];
  leaseKeepAlive: [pb.LeaseKeepAliveRequest, pb.LeaseKeepAliveResponse];
  leaseRevoke: [pb.LeaseRevokeRequest, pb.LeaseRevokeResponse];
  status: [pb.StatusRequest, pb.StatusResponse];
  revision: [pb.RevisionRequest, pb.RevisionResponse];
  registerWorkspace: [pb.RegisterWorkspaceRequest, Workspace];
  listWorkspaces: [pb.ListWorkspacesRequest, pb.ListWorkspacesResponse];
  publish: [pb.PublishRequest, pb.PublishResponse];
  hook: [pb.HookRequest, pb.HookResponse];
  reloadPolicy: [pb.ReloadPolicyRequest, pb.ReloadPolicyResponse];
  state: [pb.StateRequest, pb.StateResponse];
}
export type CallName = keyof Unary;
export type Call = <K extends CallName>(name: K, req: Unary[K][0]) => Promise<Unary[K][1]>;
export type Watch = (req: pb.WatchRequest, h: WatchHandlers) => WatchCall;

/** What a restore callback may use: calls and watches on the new connection, before anyone else uses it. */
export interface Restore {
  call: Call;
  watch: Watch;
}

/**
 * The calls sent once more when the connection dropped after they were sent: they change nothing, or may safely be
 * done twice. The same set as the Python SDK's, and `listWorkspaces`. `read` is not here: it records a dirty read, so it
 * counts as a write. `commit` is: a work lands once, and a landing asked for again answers the landing that was done
 * (`alreadyLanded`, spec/sdk.md "Landing work twice").
 * (`invalidations` marks the warnings delivered; it is here as before: a lost answer loses them.)
 */
export const RETRIED: ReadonlySet<CallName> = new Set<CallName>(['open', 'begin', 'invalidations', 'validate', 'txnLease', 'status', 'revision', 'state', 'leaseKeepAlive', 'listWorkspaces', 'commit']);

/** How long `Open` may take on a socket that exists. */
const OPEN_TIMEOUT_MS = 2000;

export const CLIENT_NAME = 'mascc-sdk-ts/0.1.0';

/** The channel options: a channel of its own subchannels (a dropped one is closed, and the next starts afresh). */
const CHANNEL_OPTIONS = { 'grpc.use_local_subchannel_pool': 1 };

export interface ClientOptions {
  /** The repository directory (absolute). */
  repo: string;
  /** The mascc program. */
  bin: string;
  env: NodeJS.ProcessEnv;
  autoStart: boolean;
  startTimeoutMs: number;
  /** Where the server is, and what goes with every call. */
  endpoint: Endpoint;
  /** The connection's options, sent in `Open` (and as the metadata of every call, by the endpoint). */
  options: pb.ConnectionOptions;
  /** The state directory (`mascc store path --json`'s `dir`): serve.log goes there. */
  stateDir: string;
}

/**
 * The mascc program is not there: the error says what was tried (a name on PATH, or a path) and where it came from
 * (the Python SDK's wording). The source is inferred from `bin` and `env`: a `mascc` option equal to MASCC_BIN reads as
 * MASCC_BIN, and an option of `mascc` without MASCC_BIN as the default.
 */
export function notFound(bin: string, env: NodeJS.ProcessEnv): MasccError {
  const tried = bin.includes(path.sep) ? bin : `\`${bin}\` on PATH`;
  const source =
    bin === 'mascc' && !env.MASCC_BIN
      ? 'the default: no `mascc` option, MASCC_BIN not set'
      : env.MASCC_BIN && bin === env.MASCC_BIN
        ? 'from MASCC_BIN'
        : 'from the `mascc` option';
  return connectionError(`the mascc program was not found: tried ${tried} (${source}). Install mascc on PATH, or name it with the \`mascc\` option or MASCC_BIN`);
}

/** Run mascc in `cwd`; its exit code, stdout and stderr. ENOENT (no such program): code `connection`. */
export function runMascc(bin: string, args: string[], cwd: string, env: NodeJS.ProcessEnv): { code: number; stdout: string; stderr: string } {
  const r = spawnSync(bin, args, { cwd, env, encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] });
  if (r.error) {
    const e = r.error as NodeJS.ErrnoException;
    if (e.code === 'ENOENT') {
      throw notFound(bin, env);
    }
    throw connectionError(`cannot run ${bin}: ${e.message}`);
  }
  return { code: r.status ?? 1, stdout: r.stdout ?? '', stderr: r.stderr ?? '' };
}

/**
 * A joined clone's state, as the coordinator's `Publish` call takes it (spec/grpc.md "Publishing without the mascc
 * binary"): its HEAD and branch, a git bundle of the commits the target (as the clone fetched it) lacks, every file that
 * differs from HEAD (`content` absent: deleted), and an operation in progress. Only git runs here, never the mascc
 * binary. null: the clone can't be read (not a git checkout, no commit).
 */
export function publishRequest(workspaceId: string, root: string): pb.PublishRequest | null {
  const git = (...args: string[]): Buffer | null => {
    // env: process.env as it is now (Bun's spawnSync, without one, uses the environment the process started with).
    const r = spawnSync('git', args, { cwd: root, env: process.env, stdio: ['ignore', 'pipe', 'pipe'], maxBuffer: 1 << 30, timeout: 60_000 });
    return r.error || r.status !== 0 ? null : r.stdout;
  };
  const text = (...args: string[]): string | null => git(...args)?.toString('utf8').trim() ?? null;
  const head = text('rev-parse', '--verify', '-q', 'HEAD');
  if (!head) return null;
  const branch = text('symbolic-ref', '-q', '--short', 'HEAD') || undefined;
  const target = text('config', '--get', 'mascc.target') || null;
  const base = target && text('rev-parse', '--verify', '-q', `refs/remotes/origin/${target}`) ? `refs/remotes/origin/${target}` : null;
  const notBase = base ? ['--not', base] : [];
  let bundle: Buffer | undefined;
  if ((text('rev-list', '--count', 'HEAD', ...notBase) ?? '0') !== '0') bundle = git('bundle', 'create', '-', 'HEAD', ...notBase) ?? undefined;
  const status = git('status', '--porcelain=v1', '-z', '--untracked-files=all', '--no-renames');
  if (!status) return null;
  const files: pb.PublishedFile[] = [];
  for (const entry of status.toString('utf8').split('\0')) {
    if (entry.length < 4) continue;
    const rel = entry.slice(3);
    const full = path.join(root, rel);
    let st: fs.Stats | null = null;
    try {
      st = fs.lstatSync(full);
    } catch {
      st = null;
    }
    if (st === null) {
      files.push({ path: rel, executable: false });
    } else if (st.isFile()) {
      try {
        files.push({ path: rel, content: fs.readFileSync(full), executable: (st.mode & 0o111) !== 0 });
      } catch {
        // unreadable now: the next publish sends it
      }
    }
  }
  const gitDir = path.join(root, '.git');
  const has = (p: string) => fs.existsSync(path.join(gitDir, p));
  let merging: string[] = [];
  try {
    merging = fs.readFileSync(path.join(gitDir, 'MERGE_HEAD'), 'utf8').split('\n').map((l) => l.trim()).filter(Boolean);
  } catch {
    merging = [];
  }
  const rebasing = has('rebase-merge') || has('rebase-apply');
  const busy = rebasing ? 'a rebase' : has('MERGE_HEAD') ? 'a merge' : has('CHERRY_PICK_HEAD') ? 'a cherry-pick' : has('REVERT_HEAD') ? 'a revert' : undefined;
  const reflog = branch ? (text('reflog', 'show', '-n', '200', '--date=unix', '--format=%H%x09%gd%x09%gs', `refs/heads/${branch}`) ?? '') : '';
  return { workspaceId, head, branch, bundle, files, merging, rebasing, busy, reflog };
}

function delay(ms: number): Promise<void> {
  return new Promise((r) => setTimeout(r, ms));
}

function isServiceError(e: unknown): e is ServiceError {
  return e instanceof Error && typeof (e as Partial<ServiceError>).code === 'number' && 'metadata' in e;
}

/**
 * A transport failure: was the call sent? grpc-js says "No connection established" when it had no connection to send
 * it on, "Channel closed before call started" when this client closed the channel first (it saw the connection go),
 * and retries by itself a call the server refused before running it ("Stream refused"). Anything else (above all
 * "Connection dropped") may have reached the server.
 */
function wasSent(e: ServiceError): boolean {
  return !(e.code === Code.UNAVAILABLE && /No connection established|Stream refused|ECONNREFUSED|ENOENT|Failed to connect|Channel closed before call started|Channel has been shut down/i.test(e.details ?? ''));
}

/** One call on one stub; a failure is the grpc-js ServiceError. */
function unaryOn<K extends CallName>(stub: pb.MasccClient, endpoint: Endpoint, name: K, req: Unary[K][0], timeoutMs?: number): Promise<Unary[K][1]> {
  return new Promise((resolve, reject) => {
    const fn = (stub as unknown as Record<string, (...a: unknown[]) => unknown>)[name]!;
    const options = timeoutMs === undefined ? {} : { deadline: Date.now() + timeoutMs };
    fn.call(stub, req, endpoint.metadata(), options, (err: ServiceError | null, res: Unary[K][1]) => (err ? reject(err) : resolve(res)));
  });
}

/** The SDK error of a failed call: the server's MasccError, or code `connection` for the transport's. */
function sdkError(e: unknown, what: string): unknown {
  if (!isServiceError(e)) return e;
  return callError(e) ?? connectionError(`${what}: ${e.details || e.message}`);
}

/** A watch: `cancel()` ends it (no more callbacks). */
export interface WatchCall {
  cancel(): void;
}

/** A server stream that can also stop reading for a while (HTTP/2 flow control then holds the server back). */
export interface StreamCall extends WatchCall {
  pause(): void;
  resume(): void;
}

/** The callbacks of a server stream: each response, and its end (as WatchHandlers'). */
export interface StreamHandlers<T> {
  data(r: T): void;
  end(e: MasccError | null): void;
}

export interface WatchHandlers {
  data(r: pb.WatchResponse): void;
  /** The stream ended: with the server's error, with code `connection` (the connection dropped), or null (it ended). */
  end(e: MasccError | null): void;
}

/**
 * The client of one repository's server. Emits `reconnect` (after a new connection replaced a lost one and the restore
 * callbacks ran) and `error` (from background reconnection).
 */
export class Client extends EventEmitter {
  private stub: pb.MasccClient | null = null;
  private connecting: Promise<pb.MasccClient> | null = null;
  private closedFlag = false;
  private opened: Hello | null = null;
  /** Callbacks run on each new connection that replaces a lost one, before any waiting call is sent. */
  private readonly restorers: Array<(r: Restore) => Promise<void>> = [];
  private everConnected = false;
  /** Set when something needs the connection back at once (leases): reconnect in the background after a drop. */
  eager: () => boolean = () => false;
  private retryTimer: NodeJS.Timeout | null = null;

  constructor(readonly o: ClientOptions) {
    super();
  }

  /** What `Open` answered on the current connection. */
  get hello(): Hello | null {
    return this.opened;
  }

  /** Whether the server is a coordinator on another machine (TCP). */
  get remote(): boolean {
    return this.o.endpoint.remote;
  }

  /** The mascc program, and the environment of the mascc processes this client starts. */
  get bin(): string {
    return this.o.bin;
  }

  get env(): NodeJS.ProcessEnv {
    return this.o.env;
  }

  get closed(): boolean {
    return this.closedFlag;
  }

  onRestore(f: (r: Restore) => Promise<void>): void {
    this.restorers.push(f);
  }

  /** Calls on the connection open now, never connecting and never retried; null when there is none. */
  current(): Call | null {
    const stub = this.stub;
    return stub ? this.direct(stub) : null;
  }

  /** The open connection, connecting (and starting a server) if needed. */
  async connection(): Promise<pb.MasccClient> {
    if (this.closedFlag) throw closedError();
    if (this.stub) return this.stub;
    if (!this.connecting) {
      this.connecting = this.connect().finally(() => {
        this.connecting = null;
      });
    }
    return this.connecting;
  }

  /**
   * One unary call, its response. A transport failure of a call that was not sent: connect again and send it. Of a
   * call that was sent: send it once more if it is in RETRIED; otherwise fail with code `connection` (`data.lost`).
   */
  async call<K extends CallName>(name: K, req: Unary[K][0]): Promise<Unary[K][1]> {
    let retried = false;
    for (let attempt = 0; ; attempt++) {
      const stub = await this.connection();
      try {
        return await unaryOn(stub, this.o.endpoint, name, req);
      } catch (e) {
        if (this.closedFlag) throw closedError();
        if (!isServiceError(e)) throw e;
        const m = callError(e);
        if (m) throw m;
        const sent = wasSent(e);
        this.dropped(stub);
        if (sent && (retried || !RETRIED.has(name))) {
          const how = retried ? 'after it was sent again' : 'which is not sent again';
          const hint = name === 'commit' ? ': commit() again answers whether it landed (alreadyLanded)' : '';
          throw new MasccError('connection', `the connection to mascc serve was lost during '${name}', ${how} (it may have been done${hint}): ${e.details}`, { lost: true, op: name });
        }
        retried ||= sent;
        if (attempt >= 3) throw connectionError(`mascc serve at ${this.o.endpoint.describe()} does not answer: ${e.details}`);
      }
    }
  }

  /** Start a watch on the connection (connecting if needed), if it is still `wanted` then. */
  async watch(req: pb.WatchRequest, h: WatchHandlers, wanted: () => boolean = () => true): Promise<WatchCall> {
    const stub = await this.connection();
    // Not wanted any more while it connected (a newer watch replaced it): never sent.
    return wanted() ? this.watchOn(stub, req, h) : { cancel: () => {} };
  }

  /** Subscribe to the event stream on the connection (connecting if needed). */
  async events(req: EventsRequest, h: StreamHandlers<EventsResponse>): Promise<StreamCall> {
    const stub = await this.connection();
    let done = false;
    let cancelled = false;
    const s: ClientReadableStream<EventsResponse> = stub.events(req, this.o.endpoint.metadata());
    const finish = (e: MasccError | null) => {
      if (done) return;
      done = true;
      if (!cancelled && !this.closedFlag) h.end(e);
    };
    s.on('data', (r: EventsResponse) => {
      if (!cancelled) h.data(r);
    });
    s.on('error', (e: ServiceError) => {
      if (cancelled || e.code === Code.CANCELLED) return finish(null);
      const m = callError(e);
      if (!m) this.dropped(stub);
      finish(m ?? new MasccError('connection', `the event stream's connection to mascc serve was lost: ${e.details}`, { lost: true, op: 'events' }));
    });
    s.on('end', () => finish(null));
    return {
      cancel: () => {
        if (cancelled) return;
        cancelled = true;
        s.cancel();
      },
      pause: () => s.pause(),
      resume: () => s.resume(),
    };
  }

  private watchOn(stub: pb.MasccClient, req: pb.WatchRequest, h: WatchHandlers): WatchCall {
    let done = false;
    let cancelled = false;
    const s: ClientReadableStream<pb.WatchResponse> = stub.watch(req, this.o.endpoint.metadata());
    const finish = (e: MasccError | null) => {
      if (done) return;
      done = true;
      if (!cancelled && !this.closedFlag) h.end(e);
    };
    s.on('data', (r: pb.WatchResponse) => {
      if (!cancelled) h.data(r);
    });
    s.on('error', (e: ServiceError) => {
      if (cancelled || e.code === Code.CANCELLED) return finish(null);
      const m = callError(e);
      if (!m) this.dropped(stub);
      finish(m ?? new MasccError('connection', `the watch's connection to mascc serve was lost: ${e.details}`, { lost: true, op: 'watch' }));
    });
    s.on('end', () => finish(null));
    return {
      cancel: () => {
        if (cancelled) return;
        cancelled = true;
        s.cancel();
      },
    };
  }

  /** Close the connection; no reconnection after it. */
  close(): void {
    this.closedFlag = true;
    if (this.retryTimer) clearTimeout(this.retryTimer);
    this.retryTimer = null;
    this.stub?.close();
    this.stub = null;
    this.o.endpoint.close();
  }

  /** Calls on one stub: the server's errors as MasccError, the transport's as code `connection`. */
  private direct(stub: pb.MasccClient): Call {
    return async (name, req) => {
      try {
        return await unaryOn(stub, this.o.endpoint, name, req);
      } catch (e) {
        throw sdkError(e, `mascc serve at ${this.o.endpoint.describe()}`);
      }
    };
  }

  /**
   * grpc-js connects a channel again by itself, also to a new server after a restart, so a dropped connection may
   * fail no call. A channel that stops being ready therefore counts as lost (as in the Python SDK): the next call
   * opens again (Open), and the restore callbacks run (the leases are kept alive, or granted again on the new server).
   */
  private watchState(stub: pb.MasccClient): void {
    const ch = stub.getChannel();
    const watch = (was: State) => {
      try {
        ch.watchConnectivityState(was, Infinity, () => {
          if (this.stub !== stub) return;
          const now = ch.getConnectivityState(false);
          if (was === State.READY && now !== State.READY) this.dropped(stub);
          else watch(now);
        });
      } catch {
        // the channel is closed
      }
    };
    watch(ch.getConnectivityState(false));
  }

  /** The stub's connection failed: close it (the next call connects again), and reconnect now if leases need it. */
  private dropped(stub: pb.MasccClient): void {
    if (this.stub !== stub) return;
    this.stub = null;
    stub.close();
    this.scheduleReconnect(100);
  }

  /** A new stub and `Open` on it, within `timeoutMs`. Fails with the server's error, or code `connection`. */
  private async openStub(timeoutMs: number): Promise<{ stub: pb.MasccClient; hello: Hello }> {
    // Connect from the event loop, not from the caller's stack. Under Bun, a connect to a Unix socket that is not
    // there (no server yet) fails inside net.connect, and when the caller was entered from native code (a Bun.serve
    // handler, a `bun test` body) Bun runs the socket's 'error' before net.connect returns, so before grpc-js listens
    // for it: an uncaught exception instead of a failed attempt (and the server never started). Bun 1.3.6.
    await new Promise<void>((resolve) => setImmediate(resolve));
    const e = this.o.endpoint;
    const stub = new pb.MasccClient(e.target(), e.credentials(), { ...CHANNEL_OPTIONS, ...e.channelOptions() });
    try {
      const r = await unaryOn(stub, e, 'open', { options: this.o.options }, timeoutMs);
      return { stub, hello: toHello(r) };
    } catch (err) {
      stub.close();
      throw sdkError(err, `no answer from mascc serve at ${e.describe()}`);
    }
  }

  private async connect(): Promise<pb.MasccClient> {
    let opened: { stub: pb.MasccClient; hello: Hello };
    try {
      opened = await this.openStub(OPEN_TIMEOUT_MS);
    } catch (e) {
      // A server's own error (`policy`, `not-enabled`, `invalid`): starting another one would not help.
      if (!(e instanceof MasccError) || e.code !== 'connection') throw e;
      if (!this.o.autoStart) {
        throw connectionError(
          `no mascc server answers at ${this.o.endpoint.describe()}, and autoStart is off: start one with \`mascc serve\` in ${this.o.repo} (${e.message})`,
        );
      }
      opened = await this.start();
    }
    const { stub, hello } = opened;
    if (this.closedFlag) {
      stub.close();
      throw closedError();
    }
    const replacing = this.everConnected;
    this.everConnected = true;
    if (replacing) {
      // Before anyone else uses the new connection: the Mascc's leases and watch are restored first.
      const r: Restore = { call: this.direct(stub), watch: (req, h) => this.watchOn(stub, req, h) };
      for (const f of this.restorers) {
        try {
          await f(r);
        } catch (e) {
          if (this.listenerCount('error')) this.emit('error', e);
        }
      }
    }
    if (this.closedFlag) {
      stub.close();
      throw closedError();
    }
    this.opened = hello;
    this.stub = stub;
    this.watchState(stub);
    if (replacing) this.emit('reconnect');
    return stub;
  }

  /** After a drop, when leases need it: connect again in the background, backing off to 2 s. */
  private scheduleReconnect(ms: number): void {
    if (this.closedFlag || this.retryTimer || !this.eager()) return;
    this.retryTimer = setTimeout(() => {
      this.retryTimer = null;
      if (this.closedFlag || this.stub) return;
      this.connection().catch((e: unknown) => {
        if (this.closedFlag) return;
        if (this.listenerCount('error')) this.emit('error', e);
        this.scheduleReconnect(Math.min(ms * 2, 2000));
      });
    }, ms);
    this.retryTimer.unref();
  }

  /**
   * Start `mascc serve --exit-with <pid>` in the repository, detached (its stderr appended to `<state dir>/serve.log`),
   * and wait for the socket to answer `Open`. Its exit code says what happened (spec/cli.md, `mascc serve`): 3,
   * another server already serves the store (keep trying the socket until the deadline: that one is used; while it
   * does not answer, start another, since the one that held the store may have been exiting: a killed server holds its
   * lock until the system has closed its files, after it stops being a process `kill(pid, 0)` finds); 4, mascc is not
   * enabled for the repository (code `not-enabled`); 1 or 2, an error (code `connection`, see serve.log).
   */
  private async start(): Promise<{ stub: pb.MasccClient; hello: Hello }> {
    const logPath = path.join(this.o.stateDir, 'serve.log');
    let exited: number | null = null;
    let spawnError: Error | null = null;
    const spawnServer = () => {
      exited = null;
      let log: number | 'ignore' = 'ignore';
      try {
        fs.mkdirSync(this.o.stateDir, { recursive: true, mode: 0o700 });
        log = fs.openSync(logPath, 'a', 0o600);
      } catch {
        // no log: the server's stderr goes nowhere
      }
      try {
        const child = spawn(this.o.bin, ['serve', '--exit-with', String(process.pid)], {
          cwd: this.o.repo,
          env: this.o.env,
          detached: true,
          stdio: ['ignore', 'ignore', log],
        });
        child.on('error', (e) => {
          spawnError = e;
        });
        child.on('exit', (code) => {
          exited = code ?? 1;
        });
        child.unref();
      } finally {
        if (typeof log === 'number') fs.closeSync(log);
      }
    };
    spawnServer();
    const deadline = Date.now() + this.o.startTimeoutMs;
    let last: unknown = null;
    for (let wait = 20; Date.now() < deadline; wait = Math.min(wait * 2, 200)) {
      if (spawnError) {
        const e = spawnError as NodeJS.ErrnoException;
        throw connectionError(
          e.code === 'ENOENT'
            ? notFound(this.o.bin, this.o.env).message
            : `cannot start mascc serve: ${e.message}`,
        );
      }
      await delay(wait);
      const code = exited as number | null;
      if (code === 4) throw new MasccError('not-enabled', `mascc is not enabled for ${this.o.repo} (run \`mascc setup\`)`);
      if (code === 1 || code === 2) throw connectionError(`mascc serve exited with code ${code} (see ${logPath})`);
      try {
        return await this.openStub(Math.max(100, Math.min(OPEN_TIMEOUT_MS, deadline - Date.now())));
      } catch (e) {
        last = e;
        if (e instanceof MasccError && e.code !== 'connection') throw e;
      }
      // Another server held the store, and does not answer: it may have been exiting (killed, its lock not yet
      // released), or still starting. Start one again: it serves if that one is gone, or exits with 3 again.
      if ((exited as number | null) === 3) spawnServer();
    }
    const code = exited as number | null;
    const why = code === null ? 'mascc serve did not answer' : code === 3 ? 'another mascc serve serves the store but did not answer' : `mascc serve exited with code ${code}`;
    const msg = last instanceof Error ? last.message : '';
    throw connectionError(`${why} within ${this.o.startTimeoutMs} ms (see ${logPath}): ${msg}`);
  }
}
