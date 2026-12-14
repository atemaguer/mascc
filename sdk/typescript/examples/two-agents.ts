// Two scripted "agents" in two workspaces (of kind `git-worktree`) of a temporary repository, driven through the SDK
// with no hooks (the port of examples/two_agents.rs). The refactorer changes the signature of area(); the reporter has
// read area() and calls it. The reporter is warned about the change while both are still working, and its landing is
// rejected once the change has landed.
//
// Run it: npm run example (in sdk/typescript; it needs the mascc program: MASCC_BIN, or mascc on the PATH).

import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { open, type LandResult, type Warnings } from '../src/index.js';

const GEOMETRY = 'def area(width, height):\n    return width * height\n';
const GEOMETRY_V2 = 'def area(width, height, unit):\n    return f"{width * height} {unit}"\n';
const REPORT = 'from geometry import area\n\n\ndef summary():\n    return area(2, 3)\n';

/** What the run produced. */
export interface Outcome {
  warnings: Warnings;
  landed: LandResult;
  rejected: LandResult;
}

function git(cwd: string, args: string[]): void {
  execFileSync('git', ['-c', 'user.name=demo', '-c', 'user.email=demo@example.com', ...args], { cwd, env: process.env, stdio: ['ignore', 'ignore', 'pipe'] });
}

function write(cwd: string, file: string, text: string): void {
  fs.writeFileSync(path.join(cwd, file), text);
}

/** The demo; `say` gets each line it prints. */
export async function twoAgents(say: (line: string) => void): Promise<Outcome> {
  // A repository with one commit on main, and one workspace (made with `git worktree add`, on its own branch) per agent.
  const dir = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), 'mascc-two-agents-')));
  const ownHome = process.env.MASCC_HOME === undefined;
  if (ownHome) process.env.MASCC_HOME = path.join(dir, 'mascc-home'); // keep this demo's state inside the temporary directory
  try {
    const repo = path.join(dir, 'repo');
    fs.mkdirSync(path.join(repo, 'src'), { recursive: true });
    git(repo, ['init', '-q', '-b', 'main']);
    write(repo, 'src/geometry.py', GEOMETRY);
    git(repo, ['add', '-A']);
    git(repo, ['commit', '-q', '-m', 'geometry']);
    const refactorerDir = path.join(dir, 'refactorer');
    const reporterDir = path.join(dir, 'reporter');
    git(repo, ['worktree', 'add', '-q', '-b', 'refactorer', refactorerDir]);
    git(repo, ['worktree', 'add', '-q', '-b', 'reporter', reporterDir]);

    const m = await open(repo);
    const refactorer = await m.begin({ workspace: refactorerDir, agent: 'refactorer', task: 'add-units' });
    const reporter = await m.begin({ workspace: reporterDir, agent: 'reporter', task: 'summary' });

    // The reporter reads area() and writes code that calls it.
    await reporter.observe({ kind: 'read', path: 'src/geometry.py', content: GEOMETRY });
    write(reporterDir, 'src/report.py', REPORT);
    await reporter.observe({ kind: 'write', path: 'src/report.py', before: null, after: REPORT });
    git(reporterDir, ['add', '-A']);
    git(reporterDir, ['commit', '-q', '-m', 'summary']);

    // The refactorer changes area()'s signature.
    write(refactorerDir, 'src/geometry.py', GEOMETRY_V2);
    await refactorer.observe({ kind: 'write', path: 'src/geometry.py', before: GEOMETRY, after: GEOMETRY_V2 });
    git(refactorerDir, ['commit', '-q', '-am', 'area: add a unit']);

    // Before the reporter's next step, the harness asks what invalidates its reads, and shows the warnings to the agent.
    const warnings = await reporter.invalidations();
    for (const w of warnings) {
      say(`warning for reporter: ${w.severity} ${w.kind} ${w.path ?? 'null'} ${w.symbol ?? ''} (${w.facet ?? ''}) from ${w.from.agent ?? 'null'}`);
    }
    say(m.format(warnings));

    // The refactorer commits first. The reporter's transaction now calls area() with the old signature: its commit is
    // rejected.
    const landed = await refactorer.commit();
    say(`refactorer: ${landed.result}`);
    const rejected = await reporter.commit();
    say(`reporter: ${rejected.result}: ${rejected.reason ?? 'null'}`);
    for (const f of rejected.blocking) say(`  ${f.severity} ${f.kind} ${f.path ?? 'null'}: ${f.message}`);
    await m.close();
    return { warnings, landed, rejected };
  } finally {
    if (ownHome) delete process.env.MASCC_HOME;
    fs.rmSync(dir, { recursive: true, force: true }); // the server this demo started sees its socket gone, and exits
  }
}

if (process.argv[1] && fs.realpathSync(process.argv[1]) === fileURLToPath(import.meta.url)) {
  await twoAgents((line) => console.log(line));
}
