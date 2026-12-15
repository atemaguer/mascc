// The API (spec/sdk.md): Mascc and Transaction over a Client of `mascc serve`'s gRPC service (spec/grpc.md).

import { EventEmitter } from 'node:events';
import path from 'node:path';
import { joinedAt } from './address.js';
import { publishRequest } from './client.js';
import type { Call, CallName, Client, Restore, Unary, Watch, WatchCall } from './client.js';
import { closedError, MasccError } from './errors.js';
import { EVENT_KINDS, EventStream, type EventKind, type EventsOptions, type MasccEvent } from './events.js';
import type { WatchResponse } from './gen/mascc/v1/mascc.js';
import type {
  AbortOptions, AbortResult, BeginOptions, Finding, LandOptions, LandResult, Lease, LeaseRevoked, Observation, ObserveResult,
  PolicyReload, PrepareOptions, StateOptions, WorkState, PrepareResult, ReadOptions, ServerLease, ServerStatus, SyncResult, UncommittedRead, ValidateOptions, Warning,
  Envelope, Hunk, InvalidationsOptions, Lines, WarningFilter,
  Warnings, WatchEvent, Workspace, HookOptions, HookResult,
} from './types.js';
import {
  filterTo, fromAbort, fromError, fromEvent, fromFinding, fromHandle, fromInvalidations, fromLand, fromLease, fromPrepare, fromRead,
  fromStatus, fromSync, fromWorkspace, toHandle, toObservation, type Handle, type Hello,
} from './wire.js';

const FINDING_IDS = new Set(['ww', 'stale_read', 'write_skew', 'phantom', 'dirty_read', 'read_version_mismatch', 'isolation_violation', 'opaque']);
/** The kind of the workspaces that `begin` finds by a path. */
const GIT_WORKTREE = 'git-worktree';
const CLONE = 'clone';
const HEADER = '[mascc] Warnings about parallel work in this repository:';
/** The first line of a block of `n` warnings: how many follow (HEADER when none does, only a line about held ones; crates/stig/live live.rs `header`). */
function header(n: number): string {
  return n === 0 ? HEADER : `[mascc] ${n} warning${n === 1 ? '' : 's'} about parallel work in this repository:`;
}
/** The line that ends a warning that shows a peer's code: it stays last, after the envelope and the hunks. */
const SEE_PREFIX = '  See their current code: ';

/** One warning line: `- [<severity>] <message> [<finding id>]`, the id at the end of the message's first line; then its envelope and hunks. */
function noticeLine(w: Warning, noCommands = false): string {
  const lines = w.text.split('\n');
  lines[0] = FINDING_IDS.has(w.kind) ? `- [${w.severity}] ${lines[0]} [${w.kind}]` : `- [${w.severity}] ${lines[0]}`;
  const see = lines.length > 1 && lines[lines.length - 1].startsWith(SEE_PREFIX) ? [lines.pop() as string] : [];
  const [head, tail] = extraLines(w, noCommands);
  return [...lines, ...head, ...tail, ...see].join('\n');
}

function lineWhere(path: string, lines: Lines | null): string {
  if (lines && lines[0] === lines[1]) return `${path} line ${lines[0]}`;
  if (lines && lines[1] > lines[0]) return `${path} lines ${lines[0]}–${lines[1]}`;
  return path;
}

/** How a touch matched by name only: the envelope says the change may concern the agent. */
const NAME_HOWS = ['uses', 'read-uses', 'removes'];

/** The envelope's lines under a warning (crates/stig/live envelope.rs `text`). */
export function envelopeText(e: Envelope, message: string): string[] {
  const work: string[] = [];
  if (e.who.user) work.push(`user ${e.who.user}`);
  if (e.why.task) work.push(`task "${e.why.task}"`);
  if (e.why.commitMessage) work.push(`last commit "${e.why.commitMessage}"`);
  let state = e.state ?? '';
  if (e.state === 'committed' && e.who.branch && e.notOn) state = `committed on ${e.who.branch}, not on ${e.notOn}`;
  const open = e.state === 'uncommitted' || e.state === 'committed';
  if (open && e.active === true) state += ', still being worked on';
  else if (open && e.active === false) state += ', not worked on now';
  if (state) work.push(state);
  const out: string[] = [];
  if (work.length) out.push(`  Their work: ${work.join('; ')}.`);
  const you: string[] = [];
  // A match by name says only that the change may concern the agent (the warning's text says why); the stronger words
  // are for what mascc knows: overlapping lines, and parsed code.
  const byName = e.whyYou.length > 0 && e.whyYou.every((t) => NAME_HOWS.includes(t.how));
  if (byName) {
    you.push(
      e.whyYou[0].how === 'removes'
        ? 'When both land, their new reference breaks unless one of you adapts (matched by name).'
        : 'It may concern you: a name matches, mascc did not check more.',
    );
  } else if (e.order) {
    const touch = (hows: string[]): string => {
      const t = e.whyYou.find((x) => hows.includes(x.how));
      return t ? lineWhere(t.path, t.lines) : 'this file';
    };
    const wrote = touch(['wrote', 'calls']);
    const read = touch(['read']);
    const said = orderText(e.state, e.order.relation, e.merged, wrote, read, message.includes(SAME_LINES_VERDICT));
    if (said) you.push(said);
  }
  // Not landed: in another workspace, not in the agent's files; said only when nothing above says it.
  if (open) {
    if (!you.length) you.push('Nothing is decided until one of you lands.');
  }
  else if (e.merged === true) you.push('Merged into your workspace.');
  else if (e.merged === false && e.state === 'landed') you.push('Not merged into your workspace yet.');
  if (!open) {
    if (e.blocksLanding === true) you.push('Your landing would be rejected for it now.');
    else if (e.blocksLanding === false && e.state === 'landed') you.push("It doesn't block your landing.");
  }
  if (you.length) out.push(`  For you: ${you.join(' ')}`);
  if (e.todo && !['mascc diff', 'mascc check', 'git merge'].some((c) => message.includes(c))) out.push(`  Do: ${e.todo}`);
  return out;
}

/**
 * What a warning's text says when both works changed the same lines (or definition) and neither landed: the envelope
 * then does not say the two changes will be combined (envelope.rs `SAME_LINES_VERDICT`).
 */
const SAME_LINES_VERDICT = 'will have to resolve a conflict';

/**
 * The order of the change and the agent's read or write, claiming only what is true (envelope.rs `order_text`): stale
 * only when the change landed; a change not landed meets the agent's when both land (`sameLines`: the warning says both
 * changed the same lines, so they conflict rather than combine).
 */
function orderText(state: string | null | undefined, relation: string, merged: boolean | null | undefined, wrote: string, read: string, sameLines = false): string | undefined {
  if (state === 'uncommitted' || state === 'committed') {
    if ((relation === 'after-write' || relation === 'before-write') && sameLines) return `Your change to ${wrote} and theirs overlap: they conflict when the second of you lands.`;
    if (relation === 'after-write' || relation === 'before-write') return `Your change to ${wrote} and theirs will be combined when both land; check they fit together.`;
    if (relation === 'after-read' || relation === 'before-read') return `What you read in ${read} does not have their change: they have not landed it.`;
    return undefined;
  }
  if (state === 'landed') {
    if (merged === true && relation === 'before-write') return `Your write of ${wrote} came after it.`;
    if (merged === true && relation === 'before-read') return `Your read of ${read} came after it.`;
    const said: Record<string, string> = {
      'after-write': `It came after your write of ${wrote}: what you built is stale.`,
      'before-write': `Your write of ${wrote} came after it, without it: what you built is stale.`,
      'after-read': `It came after your read of ${read}: what you looked at changed.`,
      'before-read': `Your read of ${read} came after it, without it: what you looked at is out of date.`,
    };
    return said[relation];
  }
  if (state === null || state === undefined) {
    const said: Record<string, string> = {
      'after-write': `It came after your write of ${wrote}.`,
      'before-write': `Your write of ${wrote} came after it.`,
      'after-read': `It came after your read of ${read}.`,
      'before-read': `Your read of ${read} came after it.`,
    };
    return said[relation];
  }
  return undefined;
}

function hunkLines(hunks: Hunk[], more: number, noCommands = false): string[] {
  const out: string[] = [];
  for (const h of hunks) {
    out.push(`  Their change, ${h.path} ${h.header}:`);
    for (const l of h.lines) out.push(`    ${l}`);
  }
  if (more > 0 && hunks.length) {
    const tail = noCommands ? '.' : `: \`mascc diff --uncommitted ${hunks[0].path}\``;
    out.push(`  ${more} more ${more === 1 ? 'hunk' : 'hunks'} in this change${tail}`);
  }
  return out;
}

/** What a warning adds to its text: its envelope (under the first line), then its hunks and what to do. */
function extraLines(w: Warning, noCommands = false): [string[], string[]] {
  const hunks = hunkLines(w.hunks ?? [], w.moreHunks ?? 0, noCommands);
  const env = w.envelope ? envelopeText(w.envelope, `${w.text}\n${hunks.join('\n')}`) : [];
  return [env.filter((l) => !l.startsWith('  Do:')), [...hunks, ...env.filter((l) => l.startsWith('  Do:'))]];
}

/** The text block the hooks put in the agent's context (crates/stig/live format_notices); '' for no warnings. */
export function formatWarnings(warnings: readonly Warning[] | Warnings): string {
  const held = (warnings as Partial<Warnings>).held;
  if (!warnings.length && !held) return '';
  // automation.lander harness: the harness runs mascc, so no line tells the agent to run a mascc command.
  const noCommands = (warnings as Partial<Warnings>).noCommands === true;
  const lines = warnings.map((w) => noticeLine(w, noCommands));
  const more = (warnings as Partial<Warnings>).more ?? 0;
  if (more > 0) lines.push(noCommands ? `- …and ${more} more.` : `- …and ${more} more (run \`mascc check --live\` in this workspace to see all).`);
  if (held) lines.push(held);
  return `${header(warnings.length)}\n${lines.join('\n')}`;
}

function noAnswer(what: string): MasccError {
  return new MasccError('internal', `mascc serve: the answer has no ${what}`);
}

type InvalidateListener = (w: Warning, txn: Transaction) => void;
/** A `ready_to_land` event (`automation.lander: harness`), and the transaction begun here that it is about, if any. */
type ReadyListener = (e: WatchEvent, txn: Transaction | undefined) => void;
/** An `unprepare` event: a write put a prepared transaction back to active (its prepared review is void). */
type UnpreparedListener = (e: WatchEvent, txn: Transaction | undefined) => void;
type ErrorListener = (err: unknown) => void;
/** An event of the event stream (`m.on('landed', fn)` and the other stream kinds but `ready`). */
type StreamListener = (e: MasccEvent) => void;

/** The event-stream kinds `on()` takes: all but `ready`, which is the harness lander's `ready_to_land` (on('ready')). */
const ON_KINDS: readonly string[] = EVENT_KINDS.filter((k) => k !== 'ready');
type OnKind = Exclude<EventKind, 'ready'>;

/** mascc for one repository (spec/sdk.md `Mascc`). Get one with `open()`. */
export class Mascc {
  private readonly emitter = new EventEmitter();
  private readonly txns = new Set<Transaction>();
  /** The server leases this Mascc granted itself (`leaseTtl`), by session. */
  private readonly leases = new Map<string, ServerLease>();
  private keepTimer: NodeJS.Timeout | null = null;
  /**
   * The watch feeding `on('invalidate')`. `watchRev`: the revision it has seen up to (where the server said it starts,
   * then each event's): after a dropped connection it watches again from there.
   */
  private watching = false;
  private watchCall: WatchCall | null = null;
  private watchGen = 0;
  private watchRev = 0;
  private watchBackoff = 100;
  private watchTimer: NodeJS.Timeout | null = null;
  private closedFlag = false;
  /** The subscriptions `events()` gave out (closed with the Mascc), and the one that feeds `on(<stream kind>)`. */
  private readonly streams = new Set<EventStream>();
  private onStream: EventStream | null = null;
  private restartPending = false;

  /** @internal Use `open()`. */
  constructor(
    /** @internal */ readonly client: Client,
    private readonly leaseTtl: number | null,
    /** @internal */ readonly signals?: WarningFilter,
  ) {
    client.eager = () => !this.closedFlag && this.leases.size > 0;
    client.on('error', (e: unknown) => this.error(e));
    client.onRestore((r) => this.restore(r));
  }

  /** What the server said when the connection opened: `server`, `version`, `store`, `pid`, `revision`. */
  get server(): Hello | null {
    return this.client.hello;
  }

  /** @internal Throws `closed` once closed. */
  live(): void {
    if (this.closedFlag) throw closedError();
  }

  /** @internal A call on the connection, retried as client.ts says. */
  async call<K extends CallName>(name: K, req: Unary[K][0]): Promise<Unary[K][1]> {
    this.live();
    try {
      return await this.client.call(name, req);
    } catch (e) {
      if (this.closedFlag) throw closedError();
      throw e;
    }
  }

  /** The workspaces of the repository: `register` one that a harness made itself, `list` them. */
  get workspaces(): Workspaces {
    return new Workspaces(this);
  }

  /**
   * Start, or continue, the transaction of one workspace: a `Workspace`, its id, or a path to a directory inside a
   * `git-worktree` workspace. Writes nothing to the store until the first observation. With automatic leases
   * (`leaseTtl`, default 60 s), the session gets a server lease, kept alive while this Mascc is open.
   *
   * Errors: `closed`; `not-a-workspace`.
   */
  async begin(o: BeginOptions): Promise<Transaction> {
    let workspace = o.workspace;
    let clone: string | null = null;
    if (this.client.remote && typeof workspace === 'string' && !isWorkspaceId(workspace)) {
      // The coordinator can't read this machine: the clone's own config names its workspace.
      const j = joinedAt(workspace);
      if (!j) throw new MasccError('not-a-workspace', `${path.resolve(workspace)} is not a clone joined to a coordinator on another machine (mascc workspace join)`);
      workspace = j.workspaceId;
      clone = j.root;
    }
    const r = await this.call('begin', { ...where(workspace), agent: o.agent ?? undefined, task: o.task ?? undefined, session: o.session ?? undefined, owner: o.owner ?? undefined });
    if (!r.txn) throw noAnswer('handle');
    const { handle, id } = fromHandle(r.txn);
    const t = new Transaction(this, handle, id);
    t.clone = clone;
    this.txns.add(t);
    if (this.leaseTtl) await this.ensureLease(t.session);
    return t;
  }

  /**
   * `on('invalidate', fn)`: each new invalidation of a transaction begun here is passed to `fn(warning, txn)` and counts
   * as delivered. Pushed by the server: a `Watch` of its `invalidate` events, each followed by `invalidations()` of the
   * transaction it names. `on('error', fn)`: errors of that background work (and of keeping leases alive and
   * reconnecting), and of an automatic sync in `observe`. Without an error listener, `observe` throws its automatic
   * sync's error and background errors are written to stderr.
   */
  on(event: 'invalidate', fn: InvalidateListener): this;
  on(event: 'ready', fn: ReadyListener): this;
  on(event: 'unprepared', fn: UnpreparedListener): this;
  on(event: 'error', fn: ErrorListener): this;
  /**
   * `on('landed', fn)` (and `begun`, `ended`, `read`, `wrote`, `synced`, `warned`, `invalidated`, `landing`, `policy`,
   * `rejected`, `deferred`, `state`, `target-moved`): each new event of that kind on the repository's event stream
   * (`events()`), from now on, of every work. One subscription serves every such listener, and names their kinds (so
   * `on('state')` asks for the opt-in `state` events: `e.state` is a `WorkState`; `on('target-moved')` for the target's
   * moves: `e.from`, `e.to`, `e.who`, `e.sentence`); it resumes after a gap or a dropped connection.
   */
  on(event: OnKind, fn: StreamListener): this;
  on(event: 'invalidate' | 'ready' | 'unprepared' | 'error' | OnKind, fn: InvalidateListener | ReadyListener | UnpreparedListener | ErrorListener | StreamListener): this {
    if (ON_KINDS.includes(event)) {
      const had = this.streamKinds().join(',');
      this.emitter.on(event, fn as (...a: unknown[]) => void);
      if (!this.closedFlag && this.streamKinds().join(',') !== had) this.restartStream();
      return this;
    }
    const had = this.watchedKinds().join(',');
    this.emitter.on(event, fn as (...a: unknown[]) => void);
    if (event !== 'error' && !this.closedFlag && this.watchedKinds().join(',') !== had) {
      // A new kind to watch: (re)start the watch with it. Invalidations are read again only for a new invalidate listener.
      this.watching = true;
      void this.startWatch(this.watchRev || null, event === 'invalidate');
    }
    return this;
  }

  /** Remove a listener. With no `invalidate` or `ready` listener left, the watch ends. */
  off(event: 'invalidate', fn: InvalidateListener): this;
  off(event: 'ready', fn: ReadyListener): this;
  off(event: 'unprepared', fn: UnpreparedListener): this;
  off(event: 'error', fn: ErrorListener): this;
  off(event: OnKind, fn: StreamListener): this;
  off(event: 'invalidate' | 'ready' | 'unprepared' | 'error' | OnKind, fn: InvalidateListener | ReadyListener | UnpreparedListener | ErrorListener | StreamListener): this {
    if (ON_KINDS.includes(event)) {
      const had = this.streamKinds().join(',');
      this.emitter.off(event, fn as (...a: unknown[]) => void);
      if (this.streamKinds().join(',') !== had) this.restartStream();
      return this;
    }
    this.emitter.off(event, fn as (...a: unknown[]) => void);
    if (event !== 'error' && this.watching && !this.watchedKinds().length) {
      this.watching = false;
      this.stopWatch();
    }
    return this;
  }

  /**
   * The repository's event stream (spec/grpc.md "Events"): work begun and ended, what it read and wrote, syncs,
   * warnings, readiness, landings and their outcome, in revision order, as plain objects (the JSON form of
   * `mascc events --json`). From `since` (replayed from the store, then live), else from now. `for await (const e of
   * m.events({ kinds: ['landed'] }))`; `break` (or `return()`) ends it. `stream.revision` is where to resume. A gap (the
   * server could not hold more for a slow reader) is yielded as `{ kind: 'gap', resumeFrom }` and resumed from there,
   * unless `resume: false`. Errors (thrown by the iterator): `invalid` (an unknown kind or attention), `closed`.
   */
  events(o: EventsOptions = {}): EventStream {
    return this.stream(o);
  }

  private stream(o: EventsOptions, from?: Promise<number>): EventStream {
    this.live();
    const s = new EventStream(this.client, o, () => !this.closedFlag, from);
    this.streams.add(s);
    return s;
  }

  /** The stream kinds the `on()` listeners want. */
  private streamKinds(): string[] {
    return ON_KINDS.filter((k) => this.emitter.listenerCount(k) > 0);
  }

  /**
   * (Re)start the subscription that feeds `on(<stream kind>)`, from the last event it saw: once per tick, however many
   * listeners were added or removed in it (a stream cancelled in the tick it was opened would hold a gRPC handle).
   */
  private restartStream(): void {
    if (this.restartPending) return;
    this.restartPending = true;
    setImmediate(() => {
      this.restartPending = false;
      this.restartNow();
    });
  }

  private restartNow(): void {
    const kinds = this.streamKinds() as EventKind[];
    const old = this.onStream;
    const from = old?.revision ?? null;
    old?.close();
    this.onStream = null;
    if (!kinds.length || this.closedFlag) return;
    // From where the old stream was; one that had not learnt where it starts yet: from where it would have.
    const s = from !== null && from >= 0 ? this.events({ since: from, kinds }) : this.stream({ kinds }, old?.pending);
    this.onStream = s;
    void (async () => {
      try {
        for await (const e of s) {
          if (e.kind !== 'gap') this.emitter.emit(e.kind, e);
        }
      } catch (e) {
        this.error(e);
      }
    })();
  }

  /**
   * The watch event kinds the listeners want: `invalidate` (on('invalidate')), `ready_to_land` (on('ready')),
   * `unprepare` (on('unprepared')).
   */
  private watchedKinds(): string[] {
    const kinds: string[] = [];
    if (this.emitter.listenerCount('invalidate')) kinds.push('invalidate');
    if (this.emitter.listenerCount('ready')) kinds.push('ready_to_land');
    if (this.emitter.listenerCount('unprepared')) kinds.push('unprepare');
    return kinds;
  }

  /**
   * For custom agents, report reads, writes and searches with `txn.observe()` or send
   * normalized events to the CLI with `mascc hook --agent generic`.
   *
   * Hand a harness's hook payload (Claude Code's or Codex's hook input, as `mascc hook` reads it on stdin) to the
   * server, which runs the event as `mascc hook` would, with `options`' identity instead of an environment: no
   * process per event, and one server for every agent and user. The answer is what the hook would print (its
   * `additionalContext`, a deny). Errors: `closed`; `unsupported` (over TCP: a clone forwards its events instead).
   */
  async hook(payload: Record<string, unknown>, options: HookOptions = {}): Promise<HookResult> {
    const identity: Record<string, string> = {};
    const set = (k: string, v: string | undefined) => {
      if (v !== undefined && v !== null && v !== '') identity[k] = v;
    };
    set('MASCC_AGENT', options.agent);
    set('MASCC_OWNER', options.owner);
    set('MASCC_TASK', options.task);
    set('MASCC_WORKSPACE', options.workspace);
    set('MASCC_SYNC', options.sync);
    const cwd = options.cwd ?? (typeof payload.cwd === 'string' ? payload.cwd : process.cwd());
    const args = ['--agent', options.harness ?? 'claude-code'];
    const r = await this.call('hook', { args, input: JSON.stringify(payload), cwd: path.resolve(cwd), env: '', elapsed: 0, identity });
    let output: Record<string, unknown> | null = null;
    const text = r.stdout.trim();
    if (text) {
      try {
        const v: unknown = JSON.parse(text);
        if (v && typeof v === 'object' && !Array.isArray(v)) output = v as Record<string, unknown>;
      } catch {
        output = null;
      }
    }
    return { exit: r.exit, stdout: r.stdout, stderr: r.stderr, output };
  }

  /**
   * The end of an agent's turn, for a harness that runs no hooks (the Codex SDK): the `Stop` event of `session` in
   * the workspace at `cwd`, through `hook`. With `automation.landing: on-turn` it lands the workspace's committed
   * work, as a Claude Code `Stop` does.
   */
  async endTurn(cwd: string, session: string, options: HookOptions = {}): Promise<HookResult> {
    return this.hook({ hook_event_name: 'Stop', session_id: session, cwd: path.resolve(cwd), stop_hook_active: false }, { ...options, cwd });
  }

  /** The store's revision (store.md §5.1). Errors: `closed`. */
  async revision(): Promise<number> {
    const r = await this.call('revision', {});
    return r.header?.revision ?? 0;
  }

  /**
   * Read the repository's policy files now (spec/sdk.md `reloadPolicy`): what changed since mascc last looked, what of
   * it applies at once (to work in progress too) and what to new work only (the isolation level). Every call reads
   * the files anyway and the server looks at each tick; this is for an answer now, after writing the local policy (a
   * Private/Together switch). A change is recorded once, as a `policy` event on `events()`. Errors: `closed`, `policy`
   * (a file doesn't load).
   */
  async reloadPolicy(): Promise<PolicyReload> {
    const r = await this.call('reloadPolicy', {});
    return {
      changed: r.changed,
      keys: r.keys,
      atOnce: r.atOnce,
      newWork: r.newWork,
      summary: r.summary,
      profile: r.profile,
      policy: r.policy ?? {},
      before: r.before ?? {},
      after: r.after ?? {},
      revision: r.header?.revision ?? 0,
    };
  }

  /**
   * Where works stand against their target (spec/grpc.md "State"), one `WorkState` per work, as `mascc
   * state --json` prints them: behind, ahead, whether syncing the target in would fit, the landing, who lands, as of
   * when. `work`: a transaction id (`'12'`), a workspace (id or name), a branch or a task; absent: every open work (at
   * the outer level: every branch with a summary). A change of a work's state is a `state` event (`on('state', fn)`).
   * Errors: `closed`; `invalid` (a level other than inner or outer; no such work).
   */
  async state(o: StateOptions = {}): Promise<WorkState[]> {
    const r = await this.call('state', { work: o.work, level: o.level, asUser: o.as });
    return r.states as WorkState[];
  }

  /** The server's status: hook events served, watches, events kept, its leases, calls served. */
  async status(): Promise<ServerStatus> {
    return fromStatus(await this.call('status', {}));
  }

  /** The text block the hooks put in the agent's context; '' for no warnings. Starts with `[mascc]`; uses `more`. */
  format(warnings: readonly Warning[] | Warnings): string {
    return formatWarnings(warnings);
  }

  /** Grant a server lease to `session` (`ttl` in seconds, default 60). You keep it alive; `begin` does this for you. */
  async leaseGrant(session: string, ttl?: number): Promise<ServerLease> {
    const r = await this.call('leaseGrant', { session, ttl });
    return { lease: r.lease, ttl: r.ttl, session: r.session };
  }

  /** Keep a server lease alive. Errors: `lease-expired`. */
  async leaseKeepalive(lease: number): Promise<{ lease: number; ttl: number }> {
    const r = await this.call('leaseKeepAlive', { lease });
    return { lease: r.lease, ttl: r.ttl };
  }

  /** Revoke a server lease: its session's open transactions expire at once (not aborted). Errors: `lease-expired`. */
  async leaseRevoke(lease: number): Promise<LeaseRevoked> {
    for (const [s, l] of this.leases) if (l.lease === lease) this.leases.delete(s);
    const r = await this.call('leaseRevoke', { lease });
    return { lease: r.lease, expired: r.expired };
  }

  /** The automatic server leases, by session. */
  get sessionLeases(): ReadonlyMap<string, ServerLease> {
    return this.leases;
  }

  /**
   * Revoke the automatic leases (their sessions' transactions expire: they stay open and landable), end the watch,
   * remove the listeners, close the connection. Safe to call twice. After it, every call fails with `closed`. Leases
   * granted with `leaseGrant` are yours: they are not revoked.
   */
  async close(): Promise<void> {
    if (this.closedFlag) return;
    const leases = [...this.leases.values()];
    this.leases.clear();
    this.watching = false;
    this.stopWatch();
    if (this.keepTimer) clearInterval(this.keepTimer);
    this.keepTimer = null;
    // On the open connection only: closing never starts a server. Best effort: errors are ignored.
    const call = this.client.current();
    if (call) await Promise.allSettled(leases.map((l) => call('leaseRevoke', { lease: l.lease })));
    this.closedFlag = true;
    for (const st of this.streams) st.close();
    this.streams.clear();
    this.onStream = null;
    this.emitter.removeAllListeners();
    this.txns.clear();
    this.client.close();
  }

  /** @internal An error of background work: to the `error` listeners, else stderr. */
  error(e: unknown): void {
    if (this.closedFlag) return;
    if (this.emitter.listenerCount('error')) this.emitter.emit('error', e);
    else process.stderr.write(`mascc: ${e instanceof Error ? e.message : String(e)}\n`);
  }

  /** @internal An error of `observe`'s automatic sync: to the `error` listeners, else thrown. */
  syncError(e: MasccError): void {
    if (this.emitter.listenerCount('error')) this.emitter.emit('error', e);
    else throw e;
  }

  // ---- leases

  private async ensureLease(session: string): Promise<void> {
    if (this.leases.has(session) || !this.leaseTtl) return;
    const r = await this.call('leaseGrant', { session, ttl: this.leaseTtl });
    this.leases.set(session, { lease: r.lease, ttl: r.ttl, session: r.session });
    if (!this.keepTimer) {
      this.keepTimer = setInterval(() => void this.keepalive(), Math.max(50, (this.leaseTtl * 1000) / 3));
      this.keepTimer.unref();
    }
  }

  /** Keep each automatic lease alive; one the server no longer has (it expired, or the server restarted) is granted again. */
  private async keepalive(call?: Call): Promise<void> {
    const send: Call = call ?? ((name, req) => this.client.call(name, req));
    for (const [session, l] of [...this.leases]) {
      if (this.closedFlag) return;
      try {
        await send('leaseKeepAlive', { lease: l.lease });
      } catch (e) {
        if (this.closedFlag || this.leases.get(session) !== l) continue;
        if (e instanceof MasccError && e.code === 'lease-expired') {
          try {
            const r = await send('leaseGrant', { session, ttl: l.ttl });
            this.leases.set(session, { lease: r.lease, ttl: r.ttl, session: r.session });
          } catch (e2) {
            if (call) throw e2;
            this.error(e2);
          }
        } else if (call) {
          throw e;
        } else {
          this.error(e);
        }
      }
    }
  }

  // ---- watch

  /**
   * Watch the `invalidate` events from `from` (null: from the store's revision now, which the server says). `refetch`:
   * then read the invalidations of every transaction (those queued before the watch, or lost to a compaction).
   * `watch`: on the given connection (a restore), not the client's. Resolves when the server said it started (or not).
   */
  private startWatch(from: number | null, refetch: boolean, watch?: Watch): Promise<void> {
    const gen = ++this.watchGen;
    this.watchCall?.cancel();
    this.watchCall = null;
    if (this.watchTimer) clearTimeout(this.watchTimer);
    this.watchTimer = null;
    const mine = () => gen === this.watchGen && this.watching && !this.closedFlag;
    const req = { fromRevision: from ?? undefined, txns: [], events: this.watchedKinds(), filter: filterTo(this.signals) };
    let id = '';
    let started: () => void = () => {};
    const created = new Promise<void>((r) => (started = r));
    const handlers = {
      data: (r: WatchResponse) => {
        if (!mine()) return started();
        if (r.created) {
          id = r.created.watchId;
          this.watchRev = Math.max(this.watchRev, r.created.fromRevision);
          this.watchBackoff = 100;
          started();
          if (refetch && this.emitter.listenerCount('invalidate')) for (const t of this.txns) this.fetch(t);
        } else if (r.event) {
          this.event(fromEvent(id, r.event));
        } else if (r.compacted) {
          // This client read too slowly: the events it missed are gone. Read the state again; watch from there.
          void this.startWatch(r.compacted.compactRevision, true);
        }
      },
      end: (e: MasccError | null) => {
        started();
        if (!mine()) return;
        if (e?.code === 'compacted') void this.startWatch(e.compactRevision ?? null, true);
        else if (e && e.code !== 'connection') this.error(e);
        else this.rewatchLater();
      },
    };
    const opened = watch ? Promise.resolve(watch(req, handlers)) : this.client.watch(req, handlers, mine);
    opened.then(
      (c) => {
        if (mine()) this.watchCall = c;
        else c.cancel();
      },
      (e: unknown) => {
        started();
        if (!mine()) return;
        this.error(e);
        if (e instanceof MasccError && e.code === 'connection') this.rewatchLater();
      },
    );
    return created;
  }

  /** The watch's connection dropped (or the server ended it): watch again from where it was, backing off to 2 s. */
  private rewatchLater(): void {
    if (!this.watching || this.closedFlag || this.watchTimer) return;
    const ms = this.watchBackoff;
    this.watchBackoff = Math.min(ms * 2, 2000);
    this.watchTimer = setTimeout(() => {
      this.watchTimer = null;
      if (this.watching && !this.closedFlag) void this.startWatch(this.watchRev, false);
    }, ms);
    this.watchTimer.unref();
  }

  private stopWatch(): void {
    this.watchGen++;
    this.watchCall?.cancel();
    this.watchCall = null;
    if (this.watchTimer) clearTimeout(this.watchTimer);
    this.watchTimer = null;
  }

  private event(ev: WatchEvent): void {
    if (typeof ev.revision === 'number') this.watchRev = Math.max(this.watchRev, ev.revision);
    if (!this.watching || this.closedFlag) return;
    if (ev.event === 'ready_to_land' || ev.event === 'unprepare') {
      let mine: Transaction | undefined;
      for (const t of this.txns) if (ev.txn !== undefined && t.id === ev.txn) mine = t;
      this.emitter.emit(ev.event === 'unprepare' ? 'unprepared' : 'ready', ev, mine);
      return;
    }
    if (ev.event !== 'invalidate' || !this.emitter.listenerCount('invalidate')) return;
    for (const t of this.txns) if (t.session === ev.session || (ev.txn !== undefined && t.id === ev.txn)) this.fetch(t);
  }

  private readonly fetching = new Map<Transaction, boolean>();

  /** invalidations() of `t`, each passed to the listeners; one at a time per transaction (a second request waits). */
  private fetch(t: Transaction): void {
    if (this.fetching.has(t)) {
      this.fetching.set(t, true);
      return;
    }
    this.fetching.set(t, false);
    const run = async () => {
      try {
        for (;;) {
          if (!this.watching || this.closedFlag) return;
          const ws = await t.invalidations();
          for (const w of ws) this.emitter.emit('invalidate', w, t);
          if (!this.fetching.get(t)) return;
          this.fetching.set(t, false);
        }
      } finally {
        this.fetching.delete(t);
      }
    };
    run().catch((e: unknown) => this.error(e));
  }

  // ---- reconnect

  /**
   * On a new connection after a lost one: the automatic leases kept alive, or granted again if the server no longer
   * has them, and the watch from the revision it had seen. Nothing is begun again: handles are valid on any connection.
   */
  private async restore(r: Restore): Promise<void> {
    if (this.closedFlag) return;
    await this.keepalive(r.call);
    if (this.watching) await this.startWatch(this.watchRev, false, r.watch);
  }
}

/** Is `s` a workspace id (`ws-` and 16 hexadecimal digits)? Any other string given as a workspace is a path. */
export function isWorkspaceId(s: string): boolean {
  return /^ws-[0-9a-fA-F]{16}$/.test(s);
}

/** `begin`'s workspace as the request's `where`: an id as `workspaceId`, a path as a `git-worktree` locator. */
function where(w: Workspace | string): { workspaceId: string } | { locate: { kind: string; locator: string } } {
  if (typeof w !== 'string') return { workspaceId: w.id };
  if (isWorkspaceId(w)) return { workspaceId: w };
  return { locate: { kind: GIT_WORKTREE, locator: path.resolve(w) } };
}

/** The workspaces of an open repository (spec/sdk.md `workspaces`). Get them with `Mascc.workspaces`. */
export class Workspaces {
  /** @internal Use `Mascc.workspaces`. */
  constructor(private readonly m: Mascc) {}

  /**
   * Tell mascc about a workspace that a harness made itself, by its kind and where it is (for `git-worktree`: a
   * directory inside it; for `clone`: the clone's directory, whose `origin` is the repository's shared remote; both
   * relative to the current directory or absolute), and get it with its id. `owner`: who it is for (an agent
   * session's id), if anyone.
   *
   * Errors: `closed`; `unsupported` (a kind this version can't register: every kind but `git-worktree` and
   * `clone`); `not-a-workspace` (the locator names no workspace of the kind, or a clone of another remote); `invalid`.
   */
  async register(kind: string, locator: string, owner?: string): Promise<Workspace> {
    const loc = kind === GIT_WORKTREE || kind === CLONE ? path.resolve(locator) : locator;
    return fromWorkspace(await this.m.call('registerWorkspace', { workspace: { kind, locator: loc }, owner: owner ?? undefined }));
  }

  /** The workspaces mascc knows. Errors: `closed`. */
  async list(): Promise<Workspace[]> {
    const r = await this.m.call('listWorkspaces', {});
    return r.workspaces.map(fromWorkspace);
  }
}

/**
 * One workspace's transaction (spec/sdk.md `Transaction`): what its agent reads, writes and searches, until it is
 * committed (lands) or aborted. Methods act on the newest open transaction of the workspace.
 */
export class Transaction {
  /** The id of the transaction's workspace. */
  readonly workspaceId: string;
  readonly session: string;
  readonly agent: string | null;
  readonly task: string | null;
  /** The id of the workspace's open transaction, as last seen (null before the first observation). */
  id: number | null;
  /** @internal A clone of this machine on a coordinator on another machine: its root (it publishes before reads of it). */
  clone: string | null = null;

  /** @internal Use `Mascc.begin()`. */
  constructor(
    private readonly m: Mascc,
    private readonly handle: Handle,
    id: number | null,
  ) {
    this.workspaceId = handle.workspaceId;
    this.session = handle.session;
    this.agent = handle.agent;
    this.task = handle.task;
    this.id = id;
  }

  /** The handle the calls name this transaction by. */
  private get txn() {
    return toHandle(this.handle, this.id);
  }

  /**
   * A clone of this machine on a coordinator on another machine publishes its state first, with the coordinator's
   * `Publish` call (git runs here, not the mascc binary). A failure is not the caller's: the coordinator reads what was
   * published before.
   */
  private async publish(): Promise<void> {
    if (!this.clone) return;
    const req = publishRequest(this.workspaceId, this.clone);
    if (!req) return;
    try {
      await this.m.call('publish', req);
    } catch {
      // the coordinator reads what was published before
    }
  }

  /**
   * The store lease of the workspace's open transaction: `{ state, expiresAt, renewedAt }`, or null when none is open.
   * When it expires, the transaction's write locks and task reservation are released and it is `expired`, not
   * aborted: `commit()` still lands it, and the next call makes it active again. Asking is not activity: it does not
   * keep the session's server lease alive.
   */
  async lease(): Promise<Lease | null> {
    const r = await this.m.call('txnLease', { txn: this.txn });
    return r.lease ? fromLease(r.lease) : null;
  }

  /**
   * Record one thing the agent did, as one tool call in the store; warnings for other transactions are queued at once.
   * Under `automation.sync: auto` it may merge the target into the workspace (`sync` in the result); that sync's errors
   * go to the `error` listeners (else they are thrown).
   *
   * Errors: `closed`; `policy`; `connection` (the connection was lost before the answer: it may have been recorded).
   */
  async observe(o: Observation): Promise<ObserveResult> {
    this.m.live();
    await this.publish();
    const r = await this.m.call('observe', { txn: this.txn, observation: toObservation(o) });
    if (r.txnId !== undefined) this.id = r.txnId;
    const out: ObserveResult = { txn: r.txnId ?? null };
    const sync = fromSync(r.sync);
    if (sync) out.sync = sync;
    if (r.syncError) this.m.syncError(fromError(r.syncError));
    return out;
  }

  /**
   * What other transactions changed that this one read or calls, most severe first, at most `warn.max_per_delivery`;
   * marks them delivered (each is returned once).
   */
  async invalidations(o: InvalidationsOptions = {}): Promise<Warnings> {
    const filter = filterTo(o.filter ?? this.m.signals);
    return fromInvalidations(await this.m.call('invalidations', { txn: this.txn, filter, digest: o.digest ?? false, silent: o.silent ?? false }));
  }

  /**
   * Other transactions' uncommitted changes for a file (workspace-relative path) or a symbol, before they land. Recorded as
   * a dirty read. Errors: `unsupported` (an isolation other than `read-uncommitted`); `uncommitted-off`; `closed`.
   */
  async read(target: string, o: ReadOptions = { isolation: 'read-uncommitted' }): Promise<UncommittedRead> {
    return fromRead(await this.m.call('read', { txn: this.txn, target, isolation: o.isolation }));
  }

  /** Merge the target into the workspace now, if it is safe. A failure is a `skipped` result, not an error. */
  async sync(): Promise<SyncResult> {
    const r = fromSync((await this.m.call('sync', { txn: this.txn })).result);
    if (!r) throw noAnswer('sync result');
    return r;
  }

  /** Would it land? The findings `mascc check` shows for this workspace's open transactions. Errors: `no-target`. */
  async validate(o: ValidateOptions = {}): Promise<Finding[]> {
    await this.publish();
    const r = await this.m.call('validate', { txn: this.txn, target: o.target, live: o.live ?? false });
    return r.findings.map(fromFinding);
  }

  /**
   * Validate and land the transaction, as `mascc land` does. A rejection is a result, not an error. With `expect`, a
   * compare-and-swap: it fails with code `conflict` (`e.target`, `e.targetTip`, `e.revision`: the current values) when
   * the target's tip or the store's revision is not the expected one any more, and nothing changes.
   *
   * Landing work twice (spec/sdk.md): work that landed already (mascc's own landing at the end of a turn, another
   * caller's, or this call's when its answer was lost) is answered with that landing: `result` `landed`,
   * `alreadyLanded: { by, at, commit }`, nothing done now; while mascc's own landing of the work runs, this waits for it.
   * So a commit whose connection dropped after it was sent is sent once more, on a new connection.
   *
   * Errors: `no-target`; `no-transaction`; `conflict`; `policy`; `closed`; `connection` (lost twice: it may have
   * landed; `commit()` again answers whether it did).
   */
  async commit(o: LandOptions = {}): Promise<LandResult> {
    await this.publish();
    const r = await this.m.call('commit', {
      txn: this.txn,
      target: o.target,
      force: o.force ?? false,
      dryRun: o.dryRun ?? false,
      accept: o.accept ?? [],
      maxAttempts: o.maxAttempts,
      noDefer: o.noDefer ?? false,
      expect: o.expect ? { targetTip: o.expect.targetTip, revision: o.expect.revision } : undefined,
    });
    if (!r.result) throw noAnswer('landing result');
    return fromLand(r.result);
  }

  /**
   * Two-phase commit's prepare, as `mascc prepare`: validate the newest open transaction; if no finding blocks, record
   * it as prepared against the target commit it was validated against (`base`). It stays open either way. `revision`
   * is the store's after it: `commit({ expect: { targetTip: base, revision } })` fails if anything changed since.
   *
   * Errors: `no-transaction`; `no-target`; `closed`; `policy`.
   */
  async prepare(o: PrepareOptions = {}): Promise<PrepareResult> {
    await this.publish();
    return fromPrepare(await this.m.call('prepare', { txn: this.txn, target: o.target }));
  }

  /**
   * Abort the newest open transaction, as `mascc abort`: write locks released, its task's reservation too unless
   * `redo` (or the old `release: false`), and the transactions that read its unlanded changes are warned.
   *
   * Errors: `no-transaction`; `closed`.
   */
  async abort(o: AbortOptions = {}): Promise<AbortResult> {
    return fromAbort(await this.m.call('abort', { txn: this.txn, reason: o.reason, redo: Boolean(o.redo || o.release === false) }));
  }
}
