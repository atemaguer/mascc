// A real board service for the live tests (board-live.test.ts): `mascc board serve --project <p> --test`, started in a
// temporary directory of its own (its MASCC_HOME, HOME and cwd), so it needs no repository and touches none. The
// program is MASCC_BIN, else this checkout's target/release/mascc, if it has `board serve`; MASCC_BOARD_ADDR names a
// server already running instead (then the tests that restart the server or move its clock are skipped).
//
// Unlike helpers.ts this module does not need a mascc program to load: `liveBoard()` says why there is none, and the
// live tests skip with that one line.

import { spawn, spawnSync, type ChildProcess } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { credentials, Metadata } from '@grpc/grpc-js';
import { BoardClient } from '../src/gen/mascc/board/v1/board.js';

const here = path.dirname(fileURLToPath(import.meta.url));
/** sdk/typescript (this file is dist/test/board-server.js). */
const PKG = path.resolve(here, '..', '..');
const CHECKOUT = path.resolve(PKG, '..', '..');

export const PROJECT = 'sdk-ts';

export interface LiveBoard {
  /** The address to connect to. */
  address: string;
  token?: string;
  ca?: string;
  /** A server this module started (it can be restarted, and takes the test controls); false: MASCC_BOARD_ADDR's. */
  own: boolean;
  /** Stop the server and start it again on the same store (own only). Resolves once it listens again. */
  restart(): Promise<void>;
  /** Stop the server (own only); `start()` starts it again. */
  stopServer(): Promise<void>;
  /** Kill the server at once (SIGKILL: no graceful answer to the calls in flight; own only); `start()` starts it again. */
  killServer(): Promise<void>;
  start(): Promise<void>;
  /** Move the board's clock forward (spec/board.md §10.2 `mascc-board-test-advance-ms`; own only). */
  advance(ms: number): Promise<void>;
  /** Stop the server and remove its directory. */
  close(): Promise<void>;
}

/** The mascc program the live tests may start, or why there is none. */
export function program(): { bin: string } | { why: string } {
  const bin = process.env.MASCC_BIN || path.join(CHECKOUT, 'target', 'release', 'mascc');
  if (!fs.existsSync(bin)) return { why: `no mascc at ${bin} (build it with \`cargo build --release -p mascc-cli\`, or set MASCC_BIN or MASCC_BOARD_ADDR)` };
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'mascc-bh-'));
  try {
    const r = spawnSync(bin, ['board', 'serve', '--help'], { cwd: tmp, env: { ...process.env, MASCC_HOME: tmp, HOME: tmp }, encoding: 'utf8', timeout: 10_000 });
    if (r.status !== 0 || !/serve --project/.test(r.stdout + r.stderr)) return { why: `${bin} has no \`board serve\`` };
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
  return { bin };
}

/** A temporary directory with a path short enough for a Unix socket in it (macOS: 104 bytes). */
export function shortTemp(): string {
  for (const base of [os.tmpdir(), '/tmp']) {
    if (!fs.existsSync(base)) continue;
    const d = fs.realpathSync(fs.mkdtempSync(path.join(base, 'mascc-b-')));
    if (Buffer.byteLength(path.join(d, 'boards', PROJECT, 'board.sock')) < 100) return d;
    fs.rmSync(d, { recursive: true, force: true });
  }
  throw new Error('no temporary directory with a path short enough for a Unix socket');
}

const sleep = (ms: number) => new Promise<void>((r) => setTimeout(r, ms));

/** The board to run the live tests against, or why there is none (the skip reason). */
export async function liveBoard(): Promise<LiveBoard | string> {
  const addr = process.env.MASCC_BOARD_ADDR;
  if (addr) {
    const no = () => Promise.reject(new Error('not with MASCC_BOARD_ADDR'));
    return { address: addr, token: process.env.MASCC_BOARD_TOKEN, ca: process.env.MASCC_BOARD_CA, own: false, restart: no, stopServer: no, killServer: no, start: no, advance: no, close: async () => {} };
  }
  const p = program();
  if ('why' in p) return p.why;
  const dir = shortTemp();
  const sock = path.join(dir, 'boards', PROJECT, 'board.sock');
  const address = `unix:${sock}`;
  let child: ChildProcess | null = null;
  let log = '';

  const start = async () => {
    log = '';
    const c = spawn(p.bin, ['board', 'serve', '--project', PROJECT, '--test'], { cwd: dir, env: { ...process.env, MASCC_HOME: dir, HOME: dir }, stdio: ['ignore', 'ignore', 'pipe'] });
    child = c;
    let exited: number | null = null;
    c.on('exit', (code) => (exited = code ?? -1));
    c.stderr!.on('data', (d: Buffer) => (log += d.toString()));
    const until = Date.now() + 20_000;
    // Listening: the one line it writes to stderr when the socket is made.
    while (!log.includes('board.sock')) {
      if (exited !== null) throw new Error(`mascc board serve exited ${exited}: ${log}`);
      if (Date.now() > until) throw new Error(`mascc board serve did not listen within 20 s: ${log}`);
      await sleep(20);
    }
  };
  const stopServer = async (signal: NodeJS.Signals = 'SIGTERM') => {
    const c = child;
    child = null;
    if (!c || c.exitCode !== null || c.signalCode !== null) return;
    await new Promise<void>((resolve) => {
      c.once('exit', () => resolve());
      c.kill(signal);
      setTimeout(() => c.kill('SIGKILL'), 10_000).unref();
    });
  };
  const advance = async (ms: number) => {
    const stub = new BoardClient(address, credentials.createInsecure());
    try {
      const md = new Metadata();
      md.set('mascc-board-test-advance-ms', String(ms));
      await new Promise<void>((resolve, reject) => stub.open({ options: undefined }, md, (e) => (e ? reject(e) : resolve())));
    } finally {
      stub.close();
    }
  };

  await start();
  return {
    address,
    own: true,
    restart: async () => {
      await stopServer();
      await start();
    },
    stopServer: () => stopServer(),
    killServer: () => stopServer('SIGKILL'),
    start,
    advance,
    close: async () => {
      await stopServer();
      if (!process.env.MASCC_TS_KEEP) fs.rmSync(dir, { recursive: true, force: true });
    },
  };
}
