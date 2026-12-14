// A fake board service for the board client's tests: the generated service (BoardService) on a Unix socket, each
// call answered by the test's handler, or with `unsupported` (as a server answers a part it has not built). It has
// no board logic: a test's handler answers what that test needs. Every call is logged with its request and metadata.

import * as grpc from '@grpc/grpc-js';
import fs from 'node:fs';
import path from 'node:path';
import { Status as RpcStatus } from '../src/gen/google/rpc/status.js';
import * as msgs from '../src/gen/mascc/board/v1/board.js';
import { BoardService, type OpenResponse } from '../src/gen/mascc/board/v1/board.js';
import { BoardError as PbBoardError } from '../src/gen/mascc/board/v1/error.js';

export interface Logged {
  name: string;
  request: any;
  metadata: grpc.Metadata;
}

export type Handler = (call: any, cb: grpc.sendUnaryData<any>) => void;
export type Handlers = Partial<Record<keyof typeof BoardService, Handler>>;

const stopped = new WeakSet<grpc.Server>();
const serverOf = new WeakMap<object, grpc.Server>();

export function opened(): OpenResponse {
  return {
    header: { revision: 7, cursor: 'c7', replayed: false }, server: 'mascc/fake', version: '0.0.0', organisation: 'local', project: 'demo',
    board: 'main', caller: { principal: 'ada', profile: 'fx', kind: 'person' }, tier: 2, limits: undefined, parts: ['core', 'tasks'],
  };
}

export async function fakeBoard(sock: string, h: Handlers, log: Logged[] = [], all: grpc.Server[] = []): Promise<grpc.Server> {
  const s = new grpc.Server();
  all.push(s);
  const impl: Record<string, unknown> = {};
  for (const name of Object.keys(BoardService) as Array<keyof typeof BoardService>) {
    impl[name] = (call: { request: unknown; metadata: grpc.Metadata }, cb?: grpc.sendUnaryData<unknown>) => {
      serverOf.set(call, s);
      log.push({ name, request: call.request, metadata: call.metadata });
      const f = h[name] ?? (name === 'open' ? (_c: unknown, done: grpc.sendUnaryData<unknown>) => done(null, opened()) : undefined);
      // The handlers answer partial messages: made whole here, as the generated code needs them to encode.
      const Res = (msgs as unknown as Record<string, { fromPartial(o: unknown): unknown }>)[name[0]!.toUpperCase() + name.slice(1) + 'Response']!;
      if (f && cb) return f(call, (err, res) => cb(err, res ? Res.fromPartial(res) : res));
      if (f) {
        const w = call as unknown as grpc.ServerWritableStream<unknown, unknown>;
        const write = w.write.bind(w);
        w.write = ((chunk: unknown, ...rest: unknown[]) => (write as (...a: unknown[]) => boolean)(Res.fromPartial(chunk), ...rest)) as typeof w.write;
        return f(call, undefined as never);
      }
      const md = detail({ code: 'unsupported', reason: 'not-built', message: `${name} is not built in the fake` });
      if (cb) cb({ code: grpc.status.UNIMPLEMENTED, details: name, metadata: md });
      else (call as unknown as grpc.ServerWritableStream<unknown, unknown>).emit('error', { code: grpc.status.UNIMPLEMENTED, details: name, metadata: md });
    };
  }
  s.addService(BoardService, impl as grpc.UntypedServiceImplementation);
  fs.mkdirSync(path.dirname(sock), { recursive: true });
  fs.rmSync(sock, { force: true });
  await new Promise<void>((resolve, reject) => s.bindAsync(`unix:${sock}`, grpc.ServerCredentials.createInsecure(), (e) => (e && !stopped.has(s) ? reject(e) : resolve())));
  return s;
}

export function stop(s: grpc.Server): void {
  stopped.add(s);
  s.forceShutdown();
}

/** Stop the server a call came to (under Bun a server answers before its bind callback runs). */
export function stopOwn(call: unknown): void {
  stop(serverOf.get(call as object)!);
}

/** The status details of a BoardError. */
export function detail(e: Partial<PbBoardError> & { code: string }): grpc.Metadata {
  const be = PbBoardError.fromPartial(e);
  const st = RpcStatus.fromPartial({ code: 0, message: e.message ?? e.code, details: [{ typeUrl: 'type.googleapis.com/mascc.board.v1.BoardError', value: Buffer.from(PbBoardError.encode(be).finish()) }] });
  const md = new grpc.Metadata();
  md.set('grpc-status-details-bin', Buffer.from(RpcStatus.encode(st).finish()));
  return md;
}

/** Answer a call with a board error. */
export function fail(cb: grpc.sendUnaryData<unknown>, code: grpc.status, e: Partial<PbBoardError> & { code: string }): void {
  cb({ code, details: e.message ?? e.code, metadata: detail(e) });
}

export const sleep = (ms: number) => new Promise<void>((r) => setTimeout(r, ms));
