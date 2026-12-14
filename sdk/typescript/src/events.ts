// The repository's event stream (spec/grpc.md "Events", spec/sdk.md "Events"): `m.events({ since, kinds })` is an
// async iterator of plain objects, the JSON form `mascc events --json` prints; `m.on('landed', fn)` is built on it.
//
// - Ordered by revision; `stream.revision` is the revision of the last event it gave you. Subscribe again with
//   `since: stream.revision` and you get every later event, once.
// - The server holds a bounded number of events for a slow reader; past that it sends a gap and ends the stream.
//   This iterator stops reading the connection when 256 events wait unread (so the server sees a slow reader), yields
//   the gap (`{ kind: 'gap', resumeFrom }`) and, unless `resume: false`, subscribes again from `resumeFrom`: nothing
//   is lost. A dropped connection is resumed the same way, from the last event received.
// - Without `since`, the stream first asks the store's revision (`Revision`) and subscribes from it: every
//   subscription names a revision, so a connection lost before the first event (even before `started`) loses none of
//   the events written after the server answered, at the first reconnection or any later one.

import type { Client, StreamCall } from './client.js';
import { MasccError } from './errors.js';
import type { Event as PbEvent, EventsResponse } from './gen/mascc/v1/events.js';

/**
 * The kinds of event (spec/grpc.md "Events"). `state`, `target-moved` and `peeked` are opt-in: the server sends them only to a
 * subscription whose `kinds` (or `also`) name them (a subscription with no kinds gets every other kind: the default kinds;
 * `also: ['peeked']` adds one to them).
 */
export type EventKind =
  | 'begun' | 'ended' | 'read' | 'wrote' | 'synced' | 'warned' | 'ready' | 'invalidated' | 'landing' | 'landed' | 'rejected' | 'deferred' | 'policy' | 'state'
  | 'target-moved' | 'peeked';

export const EVENT_KINDS: readonly EventKind[] = ['begun', 'ended', 'read', 'wrote', 'synced', 'warned', 'ready', 'invalidated', 'landing', 'landed', 'rejected', 'deferred', 'policy', 'state', 'target-moved', 'peeked'];

/** The work an event belongs to. */
export interface EventWork {
  txn: number;
  session: string | null;
  /** The session's label, else its harness. */
  agent: string | null;
  /** The user who owns the work. */
  owner: string;
  /** The workspace's id, and its name. */
  workspace: string;
  workspaceName: string | null;
  branch: string | null;
  task: string | null;
}

/** A file a work read or wrote: merged line ranges (null: the whole file), and with `attention: 'symbols'` its symbols. */
export interface TouchedFile {
  path: string;
  lines: Array<[number, number]> | null;
  symbols?: string[];
}

/**
 * One event. Every event has `revision`, `kind`, `ts` and `work`; the rest depend on the kind: `read`/`wrote`: `files`,
 * `calls`, `fromRevision`; `warned`: `warning` (`kind`, `severity`, `path`, `sentence`, `session`, `sourceTxn`,
 * `finding`, `envelope`); `landed`/`rejected`/`deferred`: `result`, `target`, `candidate`, `files`, `checks`, `summary`,
 * `findings`, `reason`; `ended`: `status`; `ready`: `prepared`, `target`; `landing`: `target`, `auto`; `policy` (the
 * repository's policy changed; `work` is null): `by`, `profile`, `changed`, `atOnce`, `newWork`, `before`, `after`,
 * `source`, `summary` (or `error` and `summary`); `state` (a work's state changed; `work` is null for the state of a
 * branch no work is on): `state`, a `WorkState` as `state()` gives it; `target-moved` (a target branch moved; `work` is
 * null): `level`, `target`, `from`, `to`, `commits`, `who`, and for a landing `sentence` and `landing` (else null);
 * `gap`: `resumeFrom`, `reason`.
 */
export interface MasccEvent {
  revision: number;
  kind: EventKind | 'gap';
  ts: number;
  work: EventWork | null;
  [field: string]: unknown;
}

export interface EventsOptions {
  /** Every event after this revision (replayed, then live). Absent: from now. */
  since?: number | null;
  /** Only these kinds. Absent or empty: every kind but `state`, `target-moved` and `peeked`, which are sent only when named here. */
  kinds?: readonly EventKind[];
  /**
   * These kinds too: with `kinds` absent or empty, every default kind and these (`also: ['peeked']`), so that a default
   * kind a later server adds still comes. Unknown kinds are `invalid`, as in `kinds`.
   */
  also?: readonly EventKind[];
  /** Only the events of this work (transaction id), task, owner, or workspace (id or name). */
  txn?: number;
  task?: string;
  owner?: string;
  workspace?: string;
  /** How fine `read` and `wrote` are: `off`, `files` (default), `symbols`. */
  attention?: 'off' | 'files' | 'symbols';
  /** How long a burst of one work's reads (or writes) may last and still be one event (default 250; 0: per call). */
  coalesceMs?: number;
  /** How many events the server holds for this subscriber (default 1000). */
  buffer?: number;
  /** The user to subscribe for (signals.events): a local harness may name one; over TCP it is the token's user. */
  as?: string;
  /** After a gap or a dropped connection, subscribe again from where it was (default true). */
  resume?: boolean;
}

const nul = <T>(v: T | undefined): T | null => (v === undefined ? null : v);

/** An event's message as its JSON form (the one `mascc events --json` prints). */
export function fromStreamEvent(e: PbEvent): MasccEvent {
  const w = e.work;
  const out: MasccEvent = {
    revision: e.revision,
    kind: e.kind as EventKind,
    ts: e.ts,
    work: w
      ? { txn: w.txn, session: nul(w.session), agent: nul(w.agent), owner: w.owner, workspace: w.workspace, workspaceName: nul(w.workspaceName), branch: nul(w.branch), task: nul(w.task) }
      : null,
  };
  if (e.fields) Object.assign(out, e.fields);
  if (e.attention) {
    const a = e.attention;
    out.files = a.files.map((f) => {
      const t: TouchedFile = { path: f.path, lines: f.whole ? null : f.lines.map((l) => [l.start, l.end] as [number, number]) };
      if (f.symbols.length) t.symbols = f.symbols;
      return t;
    });
    out.calls = a.calls;
    out.fromRevision = a.fromRevision;
  }
  if (e.warned) {
    const x = e.warned;
    out.warning = { id: x.id, kind: x.kind, severity: x.severity, path: nul(x.path), sentence: x.sentence, session: x.session, sourceTxn: nul(x.sourceTxn), finding: nul(x.finding), envelope: nul(x.envelope) };
  }
  if (e.outcome) {
    const o = e.outcome;
    Object.assign(out, {
      result: o.result, target: o.target, candidate: nul(o.candidate), files: o.files, checks: o.checks, summary: o.summary,
      findings: o.findings.map((f) => ({ kind: f.kind, severity: f.severity, path: nul(f.path), message: f.message })), reason: nul(o.reason), targetTip: nul(o.targetTip),
    });
  }
  return out;
}

/** Unread events past which the iterator stops reading the connection, and below which it reads again. */
const HIGH = 256;
const LOW = 64;

/** An event subscription: `for await (const e of stream)`; `return()` (or `break`) ends it. */
export class EventStream implements AsyncIterableIterator<MasccEvent> {
  /** The revision of the last event this iterator gave (where `since` resumes). */
  revision: number;
  /** The user the stream is for, once the server said it. */
  user: string | null = null;
  private received: number;
  private readonly queue: MasccEvent[] = [];
  private waiting: Array<(r: IteratorResult<MasccEvent>) => void> = [];
  private failed: Array<(e: unknown) => void> = [];
  private error: unknown = null;
  private done = false;
  private call: StreamCall | null = null;
  private paused = false;
  private gen = 0;
  private backoff = 100;
  private timer: NodeJS.Timeout | null = null;

  /**
   * The revision the stream starts from: `since`, or (without one) the store's revision when the server first answered
   * (`Revision`, asked before subscribing). Every event after it is given, whatever connections are lost. Rejects only
   * if the stream fails or is closed before the server answered.
   */
  readonly origin: Promise<number>;
  private settle: { resolve(r: number): void; reject(e: unknown): void } | null = null;
  /** @internal The answer to the `Revision` this stream asked, while it is the stream's only place (it outlives close()). */
  pending: Promise<number> | undefined;

  /**
   * @internal Use `m.events()`. `from`: where an earlier stream of the same subscriber (`on()`'s, restarted) starts,
   * before the server said: this one starts there too.
   */
  constructor(private readonly client: Client, private readonly o: EventsOptions, private readonly live: () => boolean, from?: Promise<number>) {
    this.revision = o.since ?? -1;
    this.received = this.revision;
    this.origin = new Promise<number>((resolve, reject) => (this.settle = { resolve, reject }));
    this.origin.catch(() => {});
    if (o.since !== undefined && o.since !== null) {
      this.located(o.since);
      this.start(o.since);
    } else {
      this.locate(from);
    }
  }

  private located(r: number): void {
    this.settle?.resolve(r);
    this.settle = null;
  }

  /**
   * No `since`: ask the store's revision first and subscribe from it, so that every subscription (the first, and each
   * one after a lost connection) names a revision. Subscribing without one would start where the store is when the
   * request arrives, and a connection lost before `started` would lose the events written meanwhile.
   */
  private locate(from?: Promise<number>): void {
    const gen = ++this.gen;
    const mine = () => gen === this.gen && !this.done && this.live();
    const ask = from ?? this.client.call('revision', {}).then((r) => r.header?.revision ?? 0);
    this.pending = ask;
    ask.catch(() => {});
    ask.then(
      (r) => {
        if (!mine()) return;
        this.pending = undefined;
        this.located(r);
        if (this.revision < 0) this.revision = r;
        if (this.received < r) this.received = r;
        this.start(r);
      },
      (e: unknown) => {
        if (!mine()) {
          this.settle?.reject(e);
          this.settle = null;
          return;
        }
        // An earlier stream's place that never came: ask for ours.
        if (from) return this.locate();
        if (!(e instanceof MasccError) || e.code !== 'connection' || this.o.resume === false) return this.fail(e);
        const ms = this.backoff;
        this.backoff = Math.min(ms * 2, 2000);
        this.timer = setTimeout(() => {
          this.timer = null;
          if (mine()) this.locate();
        }, ms);
        this.timer.unref();
      },
    );
  }

  [Symbol.asyncIterator](): AsyncIterableIterator<MasccEvent> {
    return this;
  }

  next(): Promise<IteratorResult<MasccEvent>> {
    const e = this.queue.shift();
    if (e) {
      if (e.kind !== 'gap') this.revision = Math.max(this.revision, e.revision);
      if (this.paused && this.queue.length <= LOW) {
        this.paused = false;
        this.call?.resume();
      }
      return Promise.resolve({ value: e, done: false });
    }
    if (this.error) {
      const err = this.error;
      this.error = null;
      this.stop();
      return Promise.reject(err);
    }
    if (this.done) return Promise.resolve({ value: undefined, done: true });
    return new Promise((resolve, reject) => {
      this.waiting.push(resolve);
      this.failed.push(reject);
    });
  }

  return(): Promise<IteratorResult<MasccEvent>> {
    this.stop();
    return Promise.resolve({ value: undefined, done: true });
  }

  /** End the subscription. */
  close(): void {
    this.stop();
  }

  private stop(): void {
    this.done = true;
    this.settle?.reject(new MasccError('closed', 'the event stream was closed before it started'));
    this.settle = null;
    this.gen++;
    this.call?.cancel();
    this.call = null;
    if (this.timer) clearTimeout(this.timer);
    this.timer = null;
    for (const w of this.waiting.splice(0)) w({ value: undefined, done: true });
    this.failed = [];
  }

  private push(e: MasccEvent): void {
    const w = this.waiting.shift();
    this.failed.shift();
    if (w) {
      if (e.kind !== 'gap') this.revision = Math.max(this.revision, e.revision);
      w({ value: e, done: false });
      return;
    }
    this.queue.push(e);
    if (!this.paused && this.queue.length >= HIGH) {
      this.paused = true;
      this.call?.pause();
    }
  }

  private fail(err: unknown): void {
    this.settle?.reject(err);
    this.settle = null;
    const f = this.failed.shift();
    this.waiting.shift();
    if (f) {
      this.stop();
      f(err);
    } else {
      this.error = err;
    }
  }

  private start(since: number | null): void {
    const gen = ++this.gen;
    const mine = () => gen === this.gen && !this.done && this.live();
    const o = this.o;
    const req = {
      since: since === null || since < 0 ? undefined : since,
      kinds: [...(o.kinds ?? [])],
      also: [...(o.also ?? [])],
      txn: o.txn,
      task: o.task,
      owner: o.owner,
      workspace: o.workspace,
      attention: o.attention,
      coalesceMs: o.coalesceMs,
      buffer: o.buffer,
      asUser: o.as,
    };
    let gapped = false;
    const resume = o.resume !== false;
    this.client
      .events(req, {
        data: (r: EventsResponse) => {
          if (!mine()) return;
          if (r.started) {
            this.user = r.started.user;
            this.backoff = 100;
            if (this.received < r.started.since) this.received = r.started.since;
            if (this.revision < 0) this.revision = r.started.since;
          } else if (r.event) {
            const e = fromStreamEvent(r.event);
            this.received = Math.max(this.received, e.revision);
            this.push(e);
          } else if (r.gap) {
            gapped = true;
            this.push({ revision: r.gap.resumeFrom, kind: 'gap', ts: Date.now(), work: null, resumeFrom: r.gap.resumeFrom, reason: r.gap.reason });
            this.received = r.gap.resumeFrom;
            if (resume) this.start(r.gap.resumeFrom);
            else {
              this.done = true;
              for (const w of this.waiting.splice(0)) w({ value: undefined, done: true });
            }
          }
        },
        end: (e: MasccError | null) => {
          if (!mine() || gapped) return;
          if (e && e.code !== 'connection') return this.fail(e);
          if (!resume) {
            if (e) return this.fail(e);
            this.stop();
            return;
          }
          // The connection dropped, or the server stopped: again from the last event received, backing off to 2 s.
          const ms = this.backoff;
          this.backoff = Math.min(ms * 2, 2000);
          this.timer = setTimeout(() => {
            this.timer = null;
            if (mine()) this.start(this.received);
          }, ms);
          this.timer.unref();
        },
      })
      .then(
        (c) => {
          if (gen === this.gen && !this.done) {
            this.call = c;
            if (this.paused) c.pause();
          } else {
            // Ended while it connected: cancel it a tick later (a gRPC call cancelled in the tick it was made holds a
            // handle, and the process would not exit).
            setImmediate(() => c.cancel());
          }
        },
        (e: unknown) => {
          if (mine()) this.fail(e);
        },
      );
  }
}
