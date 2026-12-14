// Where a test may run git or make directories: only inside its own temporary directory, and never in a git
// repository other than one it made there. Checked before each git command and each directory a test makes, so a test
// whose setup failed (a clone that was not made: its path empty or missing) fails instead of running git in the
// caller's checkout. That happened under Bun: remote.test.ts ran `git commit --allow-empty` with a cwd that did not
// exist, and git ran in the worker's own branch.

import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';

function inside(root: string, p: string): boolean {
  return p.startsWith(root + path.sep);
}

/** `dir`'s real path, if it is an existing directory strictly inside `root` (a real path); else throws. */
export function within(root: string, dir: string): string {
  if (!dir) throw new Error(`refusing to work in an empty path (a directory that was not made?), outside ${root}`);
  let real: string;
  try {
    real = fs.realpathSync(dir);
  } catch {
    throw new Error(`refusing to work in ${dir}: it does not exist (it would be the caller's directory)`);
  }
  if (!fs.statSync(real).isDirectory()) throw new Error(`refusing to work in ${dir}: not a directory`);
  if (!inside(root, real)) throw new Error(`refusing to work in ${dir}: outside the test's own directory ${root}`);
  return real;
}

/**
 * `dir`, checked as `within` does and also: the git repository it is in, if any, is one inside `root`. Asked of git
 * without GIT_CEILING_DIRECTORIES (which the tests set at their root), so a repository around `root` is seen too.
 */
export function gitWithin(root: string, dir: string): string {
  const real = within(root, dir);
  const env = { ...process.env };
  delete env.GIT_CEILING_DIRECTORIES;
  delete env.GIT_DIR;
  delete env.GIT_WORK_TREE;
  const r = spawnSync('git', ['rev-parse', '--absolute-git-dir'], { cwd: real, env, encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'] });
  if (r.status === 0) {
    const gitDir = fs.realpathSync(r.stdout.trim());
    if (!inside(root, gitDir)) throw new Error(`refusing to run git in ${dir}: it is in the repository at ${gitDir}, not one of the test's own (in ${root})`);
  }
  return real;
}

/** Make `dir` (and its parents) if it is inside `root`: its nearest existing ancestor must be in `root`, or `root`. */
export function mkdirWithin(root: string, dir: string): string {
  const abs = path.resolve(dir);
  let up = abs;
  while (!fs.existsSync(up)) up = path.dirname(up);
  const real = fs.realpathSync(up);
  if (real !== root && !inside(root, real)) throw new Error(`refusing to make ${dir}: outside the test's own directory ${root}`);
  fs.mkdirSync(abs, { recursive: true });
  return abs;
}

/** Fail at once if `root` itself is in a git repository (a TMPDIR inside a checkout): its git would be the tests'. */
export function assertNoRepositoryAround(root: string): void {
  const env = { ...process.env };
  delete env.GIT_CEILING_DIRECTORIES;
  delete env.GIT_DIR;
  delete env.GIT_WORK_TREE;
  const r = spawnSync('git', ['rev-parse', '--absolute-git-dir'], { cwd: root, env, encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'] });
  if (r.status === 0) throw new Error(`the tests' directory ${root} is inside the git repository at ${r.stdout.trim()}: set TMPDIR outside it`);
}
