// Another client process, for server.test.ts: open the repository named by argv[2] (starting a server if none answers),
// print the server's pid as JSON, and stay until stdin closes (or SIGTERM). Its server was started with --exit-with this pid.

import { open } from '../../src/index.js';

const m = await open(process.argv[2]!);
process.stdout.write(JSON.stringify({ pid: m.server?.pid }) + '\n');
const stop = () => void m.close().then(() => process.exit(0));
process.stdin.resume();
process.stdin.on('end', stop);
process.on('SIGTERM', stop);
