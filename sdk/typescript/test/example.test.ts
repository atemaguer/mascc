// The two-agents example (examples/two-agents.ts) says what the Rust example (examples/two_agents.rs) says: line for
// line the same as the Rust example's binary (target/release/examples/two_agents, or MASCC_EXAMPLE_BIN) when it is
// built, and as the output docs/sdk.md shows.

import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { test } from 'node:test';
import { twoAgents } from '../examples/two-agents.js';
import { PKG, ROOT } from './helpers.js';

const CHECKOUT = path.resolve(PKG, '..', '..');

async function tsLines(): Promise<string[]> {
  const lines: string[] = [];
  const out = await twoAgents((l) => lines.push(l));
  assert.equal(out.landed.result, 'landed');
  assert.equal(out.rejected.result, 'rejected');
  assert.ok(out.warnings.some((w) => w.symbol === 'area' && w.facet === 'signature' && w.from.agent === 'refactorer'));
  return lines.join('\n').split('\n');
}

test('the example says what docs/sdk.md shows the Rust example saying', async () => {
  const doc = fs.readFileSync(path.join(CHECKOUT, 'docs', 'sdk.md'), 'utf8');
  const m = /Its output \(`cargo run -p mascc-stig-sdk --example two_agents`\):\n\n```\n([\s\S]*?)\n```/.exec(doc);
  assert.ok(m, 'docs/sdk.md has the example output');
  assert.deepEqual(await tsLines(), m[1]!.split('\n'));
});

const RUST_EXAMPLE = process.env.MASCC_EXAMPLE_BIN ?? path.join(CHECKOUT, 'target', 'release', 'examples', 'two_agents');
// Skipped with test.skip, decided up front: Bun's node:test has neither TestContext.skip() nor the `skip` option.
const withRustExample = fs.existsSync(RUST_EXAMPLE) ? test : test.skip;

withRustExample(`the example says what the Rust example says (${RUST_EXAMPLE}: cargo build --release -p mascc-stig-sdk --example two_agents)`, async () => {
  const bin = RUST_EXAMPLE;
  const r = spawnSync(bin, [], { cwd: ROOT, env: process.env, encoding: 'utf8' });
  assert.equal(r.status, 0, r.stderr);
  assert.deepEqual(await tsLines(), r.stdout.replace(/\n$/, '').split('\n'));
});
