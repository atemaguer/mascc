// Where a board service is, and what goes with every call (spec/board.md §9.2, §10.3). Separate from the stig
// client's address (src/address.ts): nothing here imports mascc.v1, reads a repository or a state directory.
//
// Two forms: `unix:<path>` (the socket of `mascc board serve`, whose file mode is the authentication), and
// `<host>:<port>` (also `https://<host>:<port>`, an IPv6 host in brackets) over TCP with TLS. A token, when given, is
// sent as `authorization: Bearer <token>` with every call; every call carries the connection's options as
// `mascc-board-options-bin`.

import { credentials as grpcCredentials, Metadata, type ChannelCredentials, type ChannelOptions } from '@grpc/grpc-js';
import fs from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import tls from 'node:tls';
import { BoardOptions } from '../gen/mascc/board/v1/board.js';

/** The metadata key of the connection's options (spec/board.md §10.3). */
export const BOARD_OPTIONS_METADATA = 'mascc-board-options-bin';

/**
 * The TLS server name sent to a board named by an IP address. grpc-js passes the target's host as the server name, an
 * IP address too, which Bun from 1.3.13 refuses (ERR_INVALID_ARG_VALUE), so no TLS connection to `127.0.0.1:<port>`
 * was ever made under Bun. The certificate is still checked against the address (`credentials()`). As the stig
 * client's IP_SERVERNAME (src/address.ts), not imported: this module imports nothing of it.
 */
export const BOARD_IP_SERVERNAME = 'localhost';

/** The longest socket path `connect` takes (sockaddr_un.sun_path less its NUL): 103 on macOS, 107 on Linux. */
const SUN_PATH_MAX = process.platform === 'darwin' ? 103 : 107;

export type BoardAddress = { kind: 'unix'; path: string } | { kind: 'tcp'; host: string; port: number };

/** A board's address as given: `unix:<path>`, or `<host>:<port>` (TLS). Throws on anything else. */
export function parseBoardAddress(address: string): BoardAddress {
  const a = address.trim();
  if (a.startsWith('unix:')) {
    let p = a.slice('unix:'.length);
    if (p.startsWith('//')) p = p.slice(2); // unix:///abs/path
    if (!p) throw new Error(`not a board address: ${address} (unix:<path>, or <host>:<port>)`);
    return { kind: 'unix', path: path.resolve(p) };
  }
  let s = a;
  for (const prefix of ['https://', 'tls://', 'tcp://']) {
    if (s.startsWith(prefix)) {
      s = s.slice(prefix.length);
      break;
    }
  }
  s = s.replace(/\/+$/, '');
  const m = s.startsWith('[') ? /^\[([^\]]+)\]:(\d+)$/.exec(s) : /^([^:/\s]+):(\d+)$/.exec(s);
  if (!m || Number(m[2]) <= 0 || Number(m[2]) > 65535) throw new Error(`not a board address: ${address} (unix:<path>, or <host>:<port>)`);
  return { kind: 'tcp', host: m[1]!, port: Number(m[2]) };
}

/** The link directories in use, removed when the process exits (one listener for all). */
const linkDirs = new Set<string>();
let exitHook = false;

function removeLinkDir(dir: string): void {
  fs.rmSync(dir, { recursive: true, force: true });
  linkDirs.delete(dir);
}

/** How to reach one board service: the gRPC target, the channel's credentials, and the metadata of every call. */
export class BoardEndpoint {
  private readonly md: Metadata;
  private linkDir: string | null = null;

  constructor(
    readonly address: BoardAddress,
    /** The connection's options (sent as metadata on every call). */
    readonly options: BoardOptions,
    token: string | undefined,
    private readonly ca: Buffer | undefined,
  ) {
    this.md = new Metadata();
    this.md.set(BOARD_OPTIONS_METADATA, Buffer.from(BoardOptions.encode(options).finish()));
    if (token) this.md.set('authorization', `Bearer ${token}`);
  }

  describe(): string {
    return this.address.kind === 'tcp' ? `${this.address.host}:${this.address.port}` : `unix:${this.address.path}`;
  }

  /**
   * The gRPC target. A socket path too long for a socket address (a deep MASCC_HOME) is reached through a short
   * symbolic link to its directory, in a private directory under /tmp, kept until `close()` or the process exits.
   */
  target(): string {
    if (this.address.kind === 'tcp') {
      const h = this.address.host;
      return h.includes(':') ? `[${h}]:${this.address.port}` : `${h}:${this.address.port}`;
    }
    const p = this.address.path;
    if (Buffer.byteLength(p) <= SUN_PATH_MAX) return `unix:${p}`;
    if (!this.linkDir) {
      const dir = fs.mkdtempSync(path.join(fs.existsSync('/tmp') ? '/tmp' : os.tmpdir(), 'mascc-board-'));
      fs.symlinkSync(path.dirname(p), path.join(dir, 'd'));
      this.linkDir = dir;
      linkDirs.add(dir);
      if (!exitHook) {
        exitHook = true;
        process.once('exit', () => [...linkDirs].forEach(removeLinkDir));
      }
    }
    return `unix:${path.join(this.linkDir, 'd', path.basename(p))}`;
  }

  /** TLS over TCP, the certificate checked against the host (an IP address too, see BOARD_IP_SERVERNAME). */
  credentials(): ChannelCredentials {
    if (this.address.kind !== 'tcp') return grpcCredentials.createInsecure();
    const host = this.address.host;
    if (!net.isIP(host)) return grpcCredentials.createSsl(this.ca ?? null);
    return grpcCredentials.createSsl(this.ca ?? null, null, null, { checkServerIdentity: (_name, cert) => tls.checkServerIdentity(host, cert) });
  }

  /** The channel options the address needs: for a board named by an IP address, the TLS server name. */
  channelOptions(): ChannelOptions {
    return this.address.kind === 'tcp' && net.isIP(this.address.host) ? { 'grpc.ssl_target_name_override': BOARD_IP_SERVERNAME } : {};
  }

  metadata(): Metadata {
    return this.md.clone();
  }

  close(): void {
    if (this.linkDir) removeLinkDir(this.linkDir);
    this.linkDir = null;
  }
}
