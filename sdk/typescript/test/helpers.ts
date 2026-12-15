// Test sandboxes, as the conformance harness builds them (crates/conformance/src/lib.rs): a temporary repository
// with workspaces wt-a and wt-b (kind `git-worktree`), its own HOME and MASCC_HOME, GIT_CEILING_DIRECTORIES at the
// sandbox, and mascc enabled with `mascc setup --no-hooks`. Nothing here runs mascc in a real repository: git and
// mascc run only in a directory inside ROOT that is in no repository but the tests' own (guard.ts), and this process
// works in ROOT, so a program started without a cwd does not run in the caller's checkout either.
//
// Importing this module sets this test process's environment and cwd (each test file runs in its own process). Every
// program is started with `env: process.env`: Bun's spawnSync without it uses the environment the process started
// with (the real HOME and MASCC_HOME), not the one set here.

import { execFileSync, spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { assertNoRepositoryAround, gitWithin, mkdirWithin } from './guard.js';

const here = path.dirname(fileURLToPath(import.meta.url));
/** sdk/typescript (this file is dist/test/helpers.js). */
export const PKG = path.resolve(here, '..', '..');
const CHECKOUT = path.resolve(PKG, '..', '..');

/** The mascc program: MASCC_BIN, else this checkout's target/release/mascc. */
export const RUST_EXAMPLE = process.env.MASCC_EXAMPLE_BIN ?? path.join(CHECKOUT, 'target', 'release', 'examples', 'two_agents');
export const MASCC = process.env.MASCC_BIN ?? path.join(CHECKOUT, 'target', 'release', 'mascc');
if (!fs.existsSync(MASCC)) throw new Error(`no mascc at ${MASCC}: run \`cargo build --release -p mascc-cli\`, or set MASCC_BIN`);

/**
 * The warning most tests make is a stale read: bob read src/app.py, alice changed foo's signature. Bob only read it, so
 * its tier is `digest` (spec/policy.md "Signals", spec/hooks.md "Warning delivery"): not pushed, not in a plain
 * `invalidations()`, but at bob's next natural break (`invalidations({ digest: true })`). A test of the push makes stale
 * reads interrupt with this policy (`signals.delivery` decides every warning of its kind, whatever its tier).
 */
export const STALE_READS_INTERRUPT = { signals: { delivery: { stale_read: 'interrupt' } } };

export const DEFAULT_FILES: Record<string, string> = {
  'src/app.py': 'def foo(a):\n    return a\n\n\ndef bar():\n    return foo(1)\n',
  'README.md': '# demo\n',
};

/** The root of every sandbox of this test process, removed at exit. */
export const ROOT = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), 'mascc-ts-')));
assertNoRepositoryAround(ROOT);
process.on('exit', () => {
  if (process.env.MASCC_TS_KEEP) return;
  // The short links to sockets in ROOT that a client killed by a signal (other-client.ts, a killed server) left.
  for (const f of fs.existsSync('/tmp') ? fs.readdirSync('/tmp') : []) {
    const link = path.join('/tmp', f, 'd');
    try {
      if (f.startsWith('mascc-') && fs.readlinkSync(link).startsWith(ROOT + path.sep)) fs.rmSync(path.join('/tmp', f), { recursive: true, force: true });
    } catch {
      // not a link dir
    }
  }
  // Servers this process started may still be writing in their state directories as they exit with it: retried.
  try {
    fs.rmSync(ROOT, { recursive: true, force: true, maxRetries: 10, retryDelay: 50 });
  } catch (e) {
    process.stderr.write(`could not remove ${ROOT}: ${String(e)}\n`);
  }
});

// The environment of this process and of every mascc process it starts.
for (const k of Object.keys(process.env)) if (k.startsWith('MASCC_') && k !== 'MASCC_TS_KEEP') delete process.env[k];
for (const k of ['CODEX_HOME', 'CLAUDE_CONFIG_DIR']) delete process.env[k];
Object.assign(process.env, {
  HOME: path.join(ROOT, 'home'),
  MASCC_HOME: path.join(ROOT, 'home', '.mascc'),
  MASCC_BIN: MASCC,
  MASCC_DAEMON: 'off',
  GIT_CEILING_DIRECTORIES: ROOT,
  GIT_AUTHOR_NAME: 'conformance',
  GIT_AUTHOR_EMAIL: 'conformance@example.com',
  GIT_COMMITTER_NAME: 'conformance',
  GIT_COMMITTER_EMAIL: 'conformance@example.com',
  GIT_CONFIG_NOSYSTEM: '1',
  NO_COLOR: '1',
  // PATH without the directories that hold a claude or codex program: `mascc setup` must not find this machine's.
  PATH: (process.env.PATH ?? '').split(':').filter((d) => d && !['claude', 'codex'].some((p) => fs.existsSync(path.join(d, p)))).join(':'),
});
mkdirWithin(ROOT, process.env.HOME!);
process.chdir(ROOT);

/** Make `dir` (and its parents), which must be inside ROOT. */
export function mkdir(dir: string): string {
  return mkdirWithin(ROOT, dir);
}

/** `dir`, real, if git may run there: an existing directory inside ROOT, in no repository but one inside ROOT. */
export function sandboxed(dir: string): string {
  return gitWithin(ROOT, dir);
}

export function git(cwd: string, args: string[]): string {
  return execFileSync('git', args, { cwd: sandboxed(cwd), env: process.env, encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] }).trim();
}

export function mascc(cwd: string, args: string[]): { code: number; stdout: string; stderr: string } {
  const r = spawnSync(MASCC, args, { cwd: sandboxed(cwd), env: process.env, encoding: 'utf8' });
  return { code: r.status ?? 1, stdout: r.stdout, stderr: r.stderr };
}

export interface SandboxOptions {
  files?: Record<string, string>;
  policy?: unknown;
  /** The `git-worktree` workspaces to make, by name (default a and b: wt-a, wt-b). */
  workspaces?: string[];
  /** Run `mascc setup --no-hooks` (default true). */
  setup?: boolean;
}

export class Sandbox {
  readonly base: string;
  readonly main: string;
  private readonly wts = new Map<string, string>();

  constructor(o: SandboxOptions = {}) {
    this.base = fs.mkdtempSync(path.join(ROOT, 'sb-'));
    this.main = path.join(this.base, 'main');
    mkdir(this.main);
    git(this.main, ['init', '-q', '-b', 'main']);
    const files = { ...(o.files ?? DEFAULT_FILES) };
    if (o.policy !== undefined) files['.mascc/policy.json'] = JSON.stringify(o.policy, null, 2) + '\n';
    for (const [rel, text] of Object.entries(files)) this.write(this.main, rel, text);
    git(this.main, ['add', '-A']);
    git(this.main, ['commit', '-q', '-m', 'init']);
    for (const name of o.workspaces ?? ['a', 'b']) this.addWorkspace(name);
    if (o.setup ?? true) {
      const r = mascc(this.main, ['setup', '--no-hooks']);
      if (r.code !== 0) throw new Error(`mascc setup failed (${r.code}): ${r.stderr}`);
    }
  }

  addWorkspace(name: string): string {
    const dir = path.join(this.base, `wt-${name}`);
    git(this.main, ['worktree', 'add', '-q', '-b', name, dir, 'main']);
    const real = fs.realpathSync(dir);
    this.wts.set(name, real);
    return real;
  }

  wt(name: string): string {
    const w = this.wts.get(name);
    if (!w) throw new Error(`no workspace ${name}`);
    return w;
  }

  write(root: string, rel: string, text: string): void {
    const p = path.join(root, rel);
    mkdir(path.dirname(p));
    fs.writeFileSync(p, text);
  }

  read(root: string, rel: string): string {
    return fs.readFileSync(path.join(root, rel), 'utf8');
  }

  /** The state directory, as `mascc store path --dir` prints it. */
  stateDir(): string {
    return mascc(this.main, ['store', 'path', '--dir']).stdout.trim();
  }

  socket(): string {
    return path.join(this.stateDir(), 'grpc.sock');
  }

  /** Remove the sandbox: a server serving it sees its socket gone, and exits. */
  cleanup(): void {
    if (!process.env.MASCC_TS_KEEP) fs.rmSync(this.base, { recursive: true, force: true });
  }
}

export function sleep(ms: number): Promise<void> {
  return new Promise((r) => setTimeout(r, ms));
}

/** Wait until `f` is true (polling every 20 ms), at most `ms`. */
export async function until(f: () => boolean | Promise<boolean>, ms = 5000): Promise<boolean> {
  const end = Date.now() + ms;
  while (Date.now() < end) {
    if (await f()) return true;
    await sleep(20);
  }
  return Boolean(await f());
}

export function alive(pid: number): boolean {
  try {
    process.kill(pid, 0);
    return true;
  } catch {
    return false;
  }
}

/** foo gains a parameter b: a change that breaks foo's callers. */
export function changeFoo(sb: Sandbox, wt: string, to = 'def foo(a, b):'): { before: string; after: string } {
  const before = sb.read(wt, 'src/app.py');
  const after = before.replace('def foo(a):', to);
  sb.write(wt, 'src/app.py', after);
  return { before, after };
}
