// TLS to a coordinator named by an IP address (src/address.ts, IP_SERVERNAME): grpc-js would pass the address as the TLS
// server name, which Bun from 1.3.13 refuses with an exception (no connection to `127.0.0.1:<port>` was ever made), so
// the SDK sends another name and checks the certificate against the address itself. remote.test.ts reaches a real
// `mascc serve --listen 127.0.0.1:0` this way; this file checks, without mascc, that the certificate is still checked
// against the address: a certificate for `localhost` only (test/fixtures/localhost-only) is refused at 127.0.0.1.
// Run under Node and Bun (npm test).

import assert from 'node:assert/strict';
import fs from 'node:fs';
import type { AddressInfo } from 'node:net';
import os from 'node:os';
import path from 'node:path';
import tls from 'node:tls';
import { after, before, test } from 'node:test';
import { fileURLToPath } from 'node:url';
import { Endpoint, IP_SERVERNAME } from '../src/address.js';
import { ConnectionOptions } from '../src/gen/mascc/v1/mascc.js';
import { MasccError, open } from '../src/index.js';
import { BoardEndpoint, BOARD_IP_SERVERNAME } from '../src/board/address.js';
import { connect, UnavailableError } from '../src/board/index.js';
import { BoardOptions } from '../src/gen/mascc/board/v1/board.js';

// dist/test/tls.test.js -> test/fixtures (tsc does not copy the PEM files).
const FIXTURE = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..', 'test', 'fixtures', 'localhost-only');
const cert = fs.readFileSync(path.join(FIXTURE, 'cert.pem'));
const key = fs.readFileSync(path.join(FIXTURE, 'key.pem'));

let server: tls.Server;
let port = 0;
const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'mascc-ts-tls-'));

before(async () => {
  server = tls.createServer({ cert, key, ALPNProtocols: ['h2'] }, (s) => s.destroy());
  server.on('tlsClientError', () => {});
  await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
  port = (server.address() as AddressInfo).port;
});

after(() => {
  server?.close();
  fs.rmSync(dir, { recursive: true, force: true });
});

/** Bun before 1.3.13: no exception for an IP address as the TLS server name, and less said about a refused certificate. */
const oldBun = ((v) => v !== undefined && v.split('.').map(Number).reduce((a, n) => a * 1000 + n, 0) < 1_003_013)(process.versions.bun);

const endpoint = (host: string): Endpoint => new Endpoint({ kind: 'tcp', host, port: 1 }, ConnectionOptions.fromPartial({}));

test('a coordinator named by an IP address gets another TLS server name; one named by a host name keeps its own', () => {
  assert.deepEqual(endpoint('127.0.0.1').channelOptions(), { 'grpc.ssl_target_name_override': IP_SERVERNAME });
  assert.deepEqual(endpoint('::1').channelOptions(), { 'grpc.ssl_target_name_override': IP_SERVERNAME });
  assert.deepEqual(endpoint('coordinator.example').channelOptions(), {});
  assert.deepEqual(new Endpoint({ kind: 'unix', path: '/nonexistent/grpc.sock' }, ConnectionOptions.fromPartial({})).channelOptions(), {});
});

test('the certificate is checked against the IP address, not the TLS server name sent', async () => {
  // The certificate names localhost (IP_SERVERNAME) and no address: were it checked against the name sent, it would pass.
  await assert.rejects(open(dir, { server: `127.0.0.1:${port}`, token: '0123456789abcdef0123456789abcdef', ca: path.join(FIXTURE, 'cert.pem') }), (e: unknown) => {
    assert.ok(e instanceof MasccError, String(e));
    assert.equal(e.code, 'connection');
    // Why, where the runtime says it: grpc-js under Bun before 1.3.13 reports only "Failed to connect" (its node:tls does
    // check the identity against the address, as here: tls.checkServerIdentity('127.0.0.1', cert)).
    if (!oldBun) assert.match(e.message, /altnames: IP: 127\.0\.0\.1 is not in the cert's list/);
    return true;
  });
});

// The board client (mascc/board) the same way: it imports nothing of the stig client, so it has its own.
const boardEndpoint = (host: string) => new BoardEndpoint({ kind: 'tcp', host, port: 1 }, BoardOptions.fromPartial({}), undefined, undefined);

test('a board named by an IP address gets another TLS server name; one named by a host name keeps its own', () => {
  assert.deepEqual(boardEndpoint('127.0.0.1').channelOptions(), { 'grpc.ssl_target_name_override': BOARD_IP_SERVERNAME });
  assert.deepEqual(boardEndpoint('::1').channelOptions(), { 'grpc.ssl_target_name_override': BOARD_IP_SERVERNAME });
  assert.deepEqual(boardEndpoint('board.example').channelOptions(), {});
  assert.deepEqual(new BoardEndpoint({ kind: 'unix', path: '/nonexistent/board.sock' }, BoardOptions.fromPartial({}), undefined, undefined).channelOptions(), {});
});

test("the board's certificate is checked against the IP address, not the TLS server name sent", async () => {
  await assert.rejects(connect(`127.0.0.1:${port}`, 'mascc1.k.c.s', { ca: path.join(FIXTURE, 'cert.pem') }), (e: unknown) => {
    assert.ok(e instanceof UnavailableError, String(e));
    if (!oldBun) assert.match(e.message, /altnames: IP: 127\.0\.0\.1 is not in the cert's list/);
    return true;
  });
});
