// Where the server is, and what goes with every call: decided here and nowhere else (spec/grpc.md "Transport").
//
// Two kinds: a Unix socket, `mascc store path --json`'s `grpcSocket` (`<state dir>/grpc.sock`), whose file mode is the
// authentication; and a coordinator on another machine, over TCP with TLS and a bearer token (the `server`, `token`
// and `ca` options of `open`, else `MASCC_SERVER`, `MASCC_TOKEN`, `MASCC_CA`, else what a clone joined with
// `mascc workspace join` names). Each has its own `target()`, `credentials()` and `metadata()`; nothing else in the
// client changes.

import { credentials as grpcCredentials, Metadata, type ChannelCredentials, type ChannelOptions } from '@grpc/grpc-js';
import fs from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import tls from 'node:tls';
import { ConnectionOptions } from './gen/mascc/v1/mascc.js';

/** The metadata key of the connection's options (spec/grpc.md "Connection options"). */
export const OPTIONS_METADATA = 'mascc-options-bin';

/** The longest socket path `connect` takes (sockaddr_un.sun_path less its NUL): 103 on macOS, 107 on Linux. */
const SUN_PATH_MAX = process.platform === 'darwin' ? 103 : 107;

/**
 * The TLS server name (SNI) sent to a coordinator named by an IP address. grpc-js sets the TLS `servername` to the
 * target's host, an IP address too; Node warns (DEP0123) and Bun from 1.3.13 throws (ERR_INVALID_ARG_VALUE: "Setting
 * the TLS ServerName to an IP address is not permitted"), so under Bun no TLS connection to `127.0.0.1:<port>` was ever
 * made. grpc-js's `grpc.ssl_target_name_override` is the only way to set another name; the certificate is still
 * checked against the IP address (`credentials()`). mascc serve has one certificate and does not read the name.
 */
export const IP_SERVERNAME = 'localhost';

export interface UnixAddress {
  kind: 'unix';
  /** The socket's path (absolute). */
  path: string;
}

export interface TcpAddress {
  kind: 'tcp';
  host: string;
  port: number;
  /** The bearer token every call carries. */
  token?: string;
  /** The certificate (PEM) the server's must be signed by; none: the usual roots. */
  ca?: Buffer;
}

export type Address = UnixAddress | TcpAddress;

/** A coordinator's address as given: `<host>:<port>` (also `https://`, `tcp://`; an IPv6 host in brackets). */
export function parseServer(server: string): { host: string; port: number } {
  let s = server.trim();
  for (const p of ['https://', 'tcp://', 'tls://', 'tcp:']) {
    if (s.startsWith(p)) {
      s = s.slice(p.length);
      break;
    }
  }
  s = s.replace(/\/+$/, '');
  const m = s.startsWith('[') ? /^\[([^\]]+)\]:(\d+)$/.exec(s) : /^([^:]+):(\d+)$/.exec(s);
  if (!m) throw new Error(`not a coordinator's address: ${server} (<host>:<port>)`);
  return { host: m[1], port: Number(m[2]) };
}

/** A clone of this machine joined to a coordinator on another machine (`mascc workspace join`), from its git config. */
export interface Joined {
  root: string;
  workspaceId: string;
  server: string;
  token?: string;
  ca?: string;
}

function configValue(text: string, section: string, key: string): string | undefined {
  let inside = false;
  let found: string | undefined;
  for (const raw of text.split('\n')) {
    const line = raw.trim();
    if (line.startsWith('[')) {
      inside = line.replace(/^\[|\]$/g, '').trim().toLowerCase() === section;
      continue;
    }
    if (!inside || line.startsWith('#') || line.startsWith(';')) continue;
    const i = line.indexOf('=');
    if (i > 0 && line.slice(0, i).trim().toLowerCase() === key) found = line.slice(i + 1).trim().replace(/^"|"$/g, '');
  }
  return found;
}

/** The joined clone that contains `dir`, if it is one (a read of its config; no git process). */
export function joinedAt(dir: string): Joined | null {
  let d = path.resolve(dir);
  for (;;) {
    const git = path.join(d, '.git');
    if (fs.existsSync(git)) {
      if (!fs.statSync(git).isDirectory()) return null;
      let text: string;
      try {
        text = fs.readFileSync(path.join(git, 'config'), 'utf8');
      } catch {
        return null;
      }
      const server = configValue(text, 'mascc', 'server');
      const workspaceId = configValue(text, 'mascc', 'workspace');
      if (!server || !workspaceId || configValue(text, 'mascc', 'coordinator')) return null;
      let token: string | undefined;
      try {
        token = fs.readFileSync(path.join(git, 'mascc-token'), 'utf8').trim() || undefined;
      } catch {
        token = undefined;
      }
      const ca = path.join(git, 'mascc-ca.pem');
      return { root: d, workspaceId, server, token, ca: fs.existsSync(ca) ? ca : undefined };
    }
    const parent = path.dirname(d);
    if (parent === d) return null;
    d = parent;
  }
}

/** The coordinator on another machine `open` talks to: the options, else the environment, else a joined clone's. */
export function remoteOf(repoDir: string, o: { server?: string; token?: string; ca?: string }, env: NodeJS.ProcessEnv): TcpAddress | null {
  const joined = joinedAt(repoDir);
  const server = o.server ?? env.MASCC_SERVER ?? joined?.server;
  if (!server || !server.trim()) return null;
  const { host, port } = parseServer(server);
  const token = o.token ?? env.MASCC_TOKEN ?? joined?.token;
  const caPath = o.ca ?? env.MASCC_CA ?? joined?.ca;
  return { kind: 'tcp', host, port, token: token?.trim() || undefined, ca: caPath ? fs.readFileSync(caPath) : undefined };
}

/** The link directories in use, removed when the process exits (one listener for all). */
const linkDirs = new Set<string>();
let exitHook = false;

function removeLinkDir(dir: string): void {
  fs.rmSync(dir, { recursive: true, force: true });
  linkDirs.delete(dir);
}

/** How to reach one server: the gRPC target, the channel's credentials, and the metadata of every call. */
export class Endpoint {
  private readonly md: Metadata;
  /** A private directory under /tmp holding a short link to the socket's directory, while this endpoint is used. */
  private linkDir: string | null = null;

  constructor(
    readonly address: Address,
    options: ConnectionOptions,
  ) {
    this.md = new Metadata();
    this.md.set(OPTIONS_METADATA, Buffer.from(ConnectionOptions.encode(options).finish()));
    if (address.kind === 'tcp' && address.token) this.md.set('authorization', `Bearer ${address.token}`);
  }

  /** Whether it is a coordinator on another machine. */
  get remote(): boolean {
    return this.address.kind === 'tcp';
  }

  /** What the address is, for messages. */
  describe(): string {
    return this.address.kind === 'tcp' ? `${this.address.host}:${this.address.port}` : this.address.path;
  }

  /**
   * The gRPC target. A socket path too long for a socket address (a deep state directory, as in a temporary HOME) is
   * reached through a short symbolic link to its directory, in a private directory under /tmp, as the server and the
   * Rust client do (crates/stig/hooks src/serve.rs). grpc-js connects again by itself, so the link stays until
   * `close()` (or the process exits).
   */
  target(): string {
    if (this.address.kind === 'tcp') {
      const h = this.address.host;
      return h.includes(':') ? `[${h}]:${this.address.port}` : `${h}:${this.address.port}`;
    }
    const p = path.resolve(this.address.path);
    if (Buffer.byteLength(p) <= SUN_PATH_MAX) return `unix:${p}`;
    if (!this.linkDir) {
      const dir = fs.mkdtempSync(path.join(fs.existsSync('/tmp') ? '/tmp' : os.tmpdir(), 'mascc-'));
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

  /**
   * The channel's credentials: TLS to a coordinator, the server's certificate signed by `ca` (else the usual roots)
   * and naming the host. A host that is an IP address is sent the TLS server name IP_SERVERNAME (`channelOptions()`), so
   * its certificate is checked here, against the address, not against the name grpc-js passes.
   */
  credentials(): ChannelCredentials {
    if (this.address.kind !== 'tcp') return grpcCredentials.createInsecure();
    const host = this.address.host;
    if (!net.isIP(host)) return grpcCredentials.createSsl(this.address.ca ?? null);
    return grpcCredentials.createSsl(this.address.ca ?? null, null, null, { checkServerIdentity: (_name, cert) => tls.checkServerIdentity(host, cert) });
  }

  /** The channel options the address needs: for a coordinator named by an IP address, the TLS server name. */
  channelOptions(): ChannelOptions {
    return this.address.kind === 'tcp' && net.isIP(this.address.host) ? { 'grpc.ssl_target_name_override': IP_SERVERNAME } : {};
  }

  /** The metadata of every call: the connection's options, and over TCP the bearer token. */
  metadata(): Metadata {
    return this.md.clone();
  }

  close(): void {
    if (this.linkDir) removeLinkDir(this.linkDir);
    this.linkDir = null;
  }
}
