// The generated code in src/gen is what `npm run generate` makes of proto/ now: generate it again into a temporary
// directory and compare, file by file. Fails when proto/ changed and src/gen was not made again (or was edited).

import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';

const PKG = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..');

function files(dir: string, base = dir): string[] {
  return fs.readdirSync(dir, { withFileTypes: true }).flatMap((e) => {
    const p = path.join(dir, e.name);
    return e.isDirectory() ? files(p, base) : [path.relative(base, p)];
  }).sort();
}

test('src/gen is up to date with proto/ (npm run generate)', () => {
  const out = fs.mkdtempSync(path.join(os.tmpdir(), 'mascc-ts-gen-'));
  try {
    const buf = path.join(PKG, 'node_modules', '.bin', 'buf');
    const r = spawnSync(buf, ['generate', '--template', 'buf.gen.yaml', '-o', out], { cwd: PKG, env: process.env, encoding: 'utf8' });
    assert.equal(r.status, 0, `buf generate failed: ${r.stderr}${r.error?.message ?? ''}`);
    const fresh = path.join(out, 'src', 'gen');
    const committed = path.join(PKG, 'src', 'gen');
    assert.deepEqual(files(committed), files(fresh), 'the same files');
    for (const f of files(fresh)) {
      assert.equal(fs.readFileSync(path.join(committed, f), 'utf8'), fs.readFileSync(path.join(fresh, f), 'utf8'), `src/gen/${f} is stale: run \`npm run generate\``);
    }
  } finally {
    fs.rmSync(out, { recursive: true, force: true });
  }
});
