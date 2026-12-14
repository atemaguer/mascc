// The board's event log as an async iterator (spec/board.md §8.4): `for await (const e of board.events(cursor))`.
//
// The stream keeps its place: the cursor of the last response (`started`, each event, `progress`, `gap`). When the
// connection is lost (a status without a BoardError), or the server ends the stream (after `gap`: the subscriber
// read too slowly), it opens again from that cursor, so no event is given twice and none is missed. A server's error
// (`compacted`, `forbidden`, ...) ends the iteration with that error. `close()` (or leaving the loop) ends it.
//
// Without a cursor the stream first asks the board's position (`Open`: its header cursor, the log's end then) and
// streams from it: no event after that is lost, even when the connection drops before the first `started`.

import type { ClientReadableStream, ServiceError } from '@grpc/grpc-js';
import { status as Code } from '@grpc/grpc-js';
import type { EventsResponse } from '../gen/mascc/board/v1/board.js';
import type { EventFilter as PbEventFilter } from '../gen/mascc/board/v1/events.js';
import { fromEvent } from './convert.js';
import { callBoardError, transportError, UnavailableError, type BoardError } from './errors.js';
import { isServiceError, type Transport } from './transport.js';
import type { BoardEvent } from './types.js';

export interface EventsOptions {
  /** Ask the server for `progress` after this long with nothing matched (its default: 10 seconds). */
  progressMs?: number;
  /** How many events the server holds for a slow subscriber before `gap` (its default: 1000). */
  buffer?: number;
  /** The longest wait between two attempts to open the stream again (default 2 seconds). */
  maxReconnectDelayMs?: number;
  /** Fail after this many attempts in a row that got no response at all (default 8). */
  maxAttempts?: number;
}

/** Above this many unread events the stream stops reading (HTTP/2 flow control holds the server back). */
const HIGH_WATER = 1000;
const LOW_WATER = 100;

export class EventStream implements AsyncIterableIterator<BoardEvent> {
  private position: string | undefined;
  private readonly queue: BoardEvent[] = [];
  private waiting: { resolve(r: IteratorResult<BoardEvent>): void; reject(e: unknown): void } | null = null;
  private failure: unknown = null;
  private done = false;
  private call: ClientReadableStream<EventsResponse> | null = null;
  private paused = false;
  private failures = 0;
  private timer: NodeJS.Timeout | null = null;
  /** How many times the stream was opened (the first, and each reconnection). */
  opens = 0;
  /**
   * The cursor the stream started at, once the server's first answer (`started`) came: from then on every event after
   * it is given. Without a cursor the stream starts at the log's end when the request arrives, so await this before
   * a write whose events the stream must see. Rejects if the stream fails or is closed before.
   */
  readonly started: Promise<string>;
  private onStarted: { resolve(c: string): void; reject(e: unknown): void } | null = null;

  constructor(
    private readonly transport: Transport,
    cursor: string | undefined,
    private readonly filter: PbEventFilter,
    private readonly o: EventsOptions = {},
  ) {
    this.position = cursor;
    this.started = new Promise<string>((resolve, reject) => (this.onStarted = { resolve, reject }));
    // Nobody need await it: a failure is also the iteration's.
    this.started.catch(() => {});
    if (cursor === undefined) this.locate();
    else this.open();
  }

  /**
   * No cursor: ask the board where its log is now (`Open`'s header cursor) and stream from there, so that every
   * subscription (the first, and each one after a lost connection) names a cursor. Subscribing without one starts at
   * the log's end when the request arrives: a connection lost before `started` would lose the events written meanwhile.
   */
  private locate(): void {
    if (this.done) return;
    this.transport.call('open', { options: this.transport.endpoint.options }, { retry: true }).then(
      (r) => {
        if (this.done) return;
        this.position = r.header?.cursor || undefined;
        this.open();
      },
      (e: unknown) => {
        if (this.done) return;
        if (e instanceof UnavailableError && e.reason === 'transport') {
          this.failures++;
          if (this.failures <= (this.o.maxAttempts ?? 8)) {
            this.timer = setTimeout(() => {
              this.timer = null;
              this.locate();
            }, Math.min(this.o.maxReconnectDelayMs ?? 2000, 25 * 2 ** (this.failures - 1)));
            return;
          }
        }
        this.fail(e);
      },
    );
  }

  /** The place in the log: events after it come next. Save it to resume later (`board.events(cursor)`). */
  get cursor(): string | undefined {
    return this.position;
  }

  [Symbol.asyncIterator](): this {
    return this;
  }

  next(): Promise<IteratorResult<BoardEvent>> {
    const e = this.queue.shift();
    if (e) {
      if (this.paused && this.queue.length <= LOW_WATER) {
        this.paused = false;
        this.call?.resume();
      }
      return Promise.resolve({ value: e, done: false });
    }
    if (this.failure) {
      const f = this.failure;
      this.failure = null;
      return Promise.reject(f);
    }
    if (this.done) return Promise.resolve({ value: undefined, done: true });
    return new Promise((resolve, reject) => {
      this.waiting = { resolve, reject };
    });
  }

  async return(): Promise<IteratorResult<BoardEvent>> {
    this.close();
    return { value: undefined, done: true };
  }

  /** End the stream: no more events, and the iteration ends. */
  close(): void {
    if (this.done) return;
    this.done = true;
    if (this.timer) clearTimeout(this.timer);
    this.timer = null;
    const c = this.call;
    this.call = null;
    c?.cancel();
    this.queue.length = 0;
    const w = this.waiting;
    this.waiting = null;
    w?.resolve({ value: undefined, done: true });
    this.onStarted?.reject(new UnavailableError('closed', 'the event stream was closed before it started'));
    this.onStarted = null;
  }

  private open(): void {
    if (this.done) return;
    this.opens++;
    let s: ClientReadableStream<EventsResponse>;
    let stub;
    try {
      ({ stream: s, stub } = this.transport.events({
        cursor: this.position,
        filter: this.filter,
        progressMs: this.o.progressMs,
        buffer: this.o.buffer,
      }));
    } catch (e) {
      return this.fail(e);
    }
    this.call = s;
    this.paused = false;
    let ended = false;
    let gap = false;
    s.on('data', (r: EventsResponse) => {
      if (this.call !== s) return;
      this.failures = 0;
      if (r.started) {
        this.position = r.started.cursor;
        this.onStarted?.resolve(r.started.cursor);
        this.onStarted = null;
      }
      else if (r.progress) this.position = r.progress.cursor;
      else if (r.gap) {
        this.position = r.gap.resumeFrom;
        gap = true;
      } else if (r.event) {
        this.position = r.event.cursor;
        this.push(fromEvent(r.event));
      }
    });
    const again = (immediately: boolean) => {
      if (ended || this.call !== s) return;
      ended = true;
      this.call = null;
      this.reopen(immediately);
    };
    s.on('error', (e: ServiceError) => {
      if (this.call !== s) return;
      if (e.code === Code.CANCELLED && this.done) return;
      const b = isServiceError(e) ? callBoardError(e) : null;
      if (b) {
        ended = true;
        this.call = null;
        return this.fail(b);
      }
      this.transport.dropped(stub);
      again(false);
    });
    s.on('end', () => again(gap));
  }

  private reopen(immediately: boolean): void {
    if (this.done) return;
    this.failures++;
    if (this.failures > (this.o.maxAttempts ?? 8)) {
      return this.fail(transportError(`the board's event stream at ${this.transport.endpoint.describe()} could not be opened again`, false));
    }
    const delay = immediately ? 0 : Math.min(this.o.maxReconnectDelayMs ?? 2000, 25 * 2 ** (this.failures - 1));
    this.timer = setTimeout(() => {
      this.timer = null;
      this.open();
    }, delay);
  }

  private push(e: BoardEvent): void {
    const w = this.waiting;
    if (w) {
      this.waiting = null;
      w.resolve({ value: e, done: false });
      return;
    }
    this.queue.push(e);
    if (!this.paused && this.queue.length >= HIGH_WATER) {
      this.paused = true;
      this.call?.pause();
    }
  }

  private fail(e: unknown): void {
    if (this.done) return;
    this.done = true;
    this.onStarted?.reject(e);
    this.onStarted = null;
    const w = this.waiting;
    this.waiting = null;
    if (w) w.reject(e as BoardError);
    else this.failure = e;
  }
}
