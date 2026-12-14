// The calls of the generated stub (src/gen/mascc/board/v1/board.ts, `BoardClient`) on one board service, and what
// happens when the transport fails (spec/board.md §11: a status without a BoardError detail is "no answer").
//
// - A call that was never sent (no connection) is sent again on a new channel, a few times, then fails with
//   `unavailable` reason `transport` (`lost: false`).
// - A call that was sent and got no answer is sent again only when doing it twice is harmless: a read, a write with an
//   idempotency key (the same key answers the same, spec/board.md §4.1), a heartbeat. Otherwise it fails with
//   `unavailable` reason `transport` and `lost: true`: it may have been done.
// - A server's error is never retried here: it is thrown as its BoardError class (errors.ts).

import { status as Code, type ClientReadableStream, type ServiceError } from '@grpc/grpc-js';
import { BoardClient, BoardService } from '../gen/mascc/board/v1/board.js';
import type { BoardEndpoint } from './address.js';
import { callBoardError, closedBoardError, transportError } from './errors.js';

type Service = typeof BoardService;
export type CallName = Exclude<keyof Service, 'events'>;
export type ReqOf<K extends keyof Service> = Parameters<Service[K]['requestSerialize']>[0];
export type ResOf<K extends keyof Service> = ReturnType<Service[K]['responseDeserialize']>;

/** The channel options: a channel with its own subchannels (a dropped one is closed, and the next starts afresh). */
const CHANNEL_OPTIONS = { 'grpc.use_local_subchannel_pool': 1 };

/** The delays before each new attempt of a call that was not sent (a server restarting on its socket). */
const NOT_SENT_DELAYS_MS = [0, 50, 200, 500, 1000];

export function isServiceError(e: unknown): e is ServiceError {
  return e instanceof Error && typeof (e as Partial<ServiceError>).code === 'number' && 'metadata' in e;
}

/** Whether a transport failure may have reached the server (as src/client.ts decides for stig). */
export function wasSent(e: ServiceError): boolean {
  return !(e.code === Code.UNAVAILABLE && /No connection established|Stream refused|ECONNREFUSED|ENOENT|Failed to connect|Channel closed before call started|Channel has been shut down/i.test(e.details ?? ''));
}

const sleep = (ms: number) => new Promise<void>((r) => setTimeout(r, ms));

export interface CallOptions {
  /** Send it again when the connection was lost after it was sent. */
  retry: boolean;
  /** A deadline for each attempt. */
  timeoutMs?: number;
}

export class Transport {
  private stub: BoardClient | null = null;
  private closedFlag = false;

  constructor(readonly endpoint: BoardEndpoint) {}

  get closed(): boolean {
    return this.closedFlag;
  }

  private current(): BoardClient {
    if (this.closedFlag) throw closedBoardError();
    this.stub ??= new BoardClient(this.endpoint.target(), this.endpoint.credentials(), { ...CHANNEL_OPTIONS, ...this.endpoint.channelOptions() });
    return this.stub;
  }

  /** Close the stub of a lost connection: the next call opens a new channel at once (no backoff of the old one). */
  dropped(stub: BoardClient): void {
    if (this.stub !== stub) return;
    this.stub = null;
    stub.close();
  }

  async call<K extends CallName>(name: K, req: ReqOf<K>, o: CallOptions): Promise<ResOf<K>> {
    let sentRetried = false;
    for (let attempt = 0; ; attempt++) {
      const stub = this.current();
      try {
        return await unaryOn(stub, this.endpoint, name, req, o.timeoutMs);
      } catch (e) {
        if (this.closedFlag) throw closedBoardError();
        if (!isServiceError(e)) throw e;
        const b = callBoardError(e);
        if (b) throw b;
        const sent = wasSent(e);
        this.dropped(stub);
        if (sent) {
          if (!o.retry || sentRetried) {
            const how = sentRetried ? 'after it was sent again' : 'which is not sent again';
            throw transportError(`the connection to the board at ${this.endpoint.describe()} was lost during '${name}', ${how} (it may have been done): ${e.details || e.message}`, true);
          }
          sentRetried = true;
          continue;
        }
        if (attempt + 1 >= NOT_SENT_DELAYS_MS.length) {
          throw transportError(`no board answers at ${this.endpoint.describe()}: ${e.details || e.message}`, false);
        }
        await sleep(NOT_SENT_DELAYS_MS[attempt + 1]!);
      }
    }
  }

  /** Open the Events stream on the current channel. */
  events(req: ReqOf<'events'>): { stream: ClientReadableStream<ResOf<'events'>>; stub: BoardClient } {
    const stub = this.current();
    return { stream: stub.events(req, this.endpoint.metadata()), stub };
  }

  close(): void {
    this.closedFlag = true;
    this.stub?.close();
    this.stub = null;
    this.endpoint.close();
  }
}

function unaryOn<K extends CallName>(stub: BoardClient, endpoint: BoardEndpoint, name: K, req: ReqOf<K>, timeoutMs?: number): Promise<ResOf<K>> {
  return new Promise((resolve, reject) => {
    const fn = (stub as unknown as Record<string, (...a: unknown[]) => unknown>)[name]!;
    const options = timeoutMs === undefined ? {} : { deadline: Date.now() + timeoutMs };
    fn.call(stub, req, endpoint.metadata(), options, (err: ServiceError | null, res: ResOf<K>) => (err ? reject(err) : resolve(res)));
  });
}
