# mascc for TypeScript

mascc (Multi-agent System Concurrency and Coordination) is a suite of concurrency and coordination tools for multi-agent systems. It has two tools, each usable on its own: **stig**, coordination through the shared work, and **the board**, coordination through communication.

`mascc` is mascc's package for Node and Bun. It holds the clients of both tools: the stig SDK (`import … from 'mascc'`), with which a harness that you write yourself reports what its agents read, write and search, and gets back invalidations, findings and landings as data; and the board's client (`mascc/board`, [below](#the-board-masccboard)). The stig SDK is a client of `mascc serve`. It has the operations of the SDK contract ([spec/sdk.md](../../spec/sdk.md)) and uses the gRPC service of `mascc serve` ([spec/grpc.md](../../spec/grpc.md), the package `mascc.v1`) over a Unix socket. It never reads the mascc store itself. All the work is done by the `mascc` program, which you need anyway for the hooks.

Requirements: Node 20 or later, git, and the `mascc` program (on the PATH, or named by `MASCC_BIN` or by the `mascc` option). Unix only (macOS, Linux), because `mascc serve` listens on a Unix socket.

## Install

The package is not published to npm. Install it from this repository:

```
cd /path/to/mascc/sdk/typescript
npm install          # installs the dependencies below, and builds dist/
cd /path/to/your/harness
npm install /path/to/mascc/sdk/typescript
```

It is an ES module with type declarations: `import { open } from 'mascc'`.

It has two runtime dependencies, both pure JavaScript (no native code):

| Package | Why |
|---|---|
| `@grpc/grpc-js` | The gRPC client: HTTP/2 over the Unix socket, calls and the `Watch` stream. |
| `@bufbuild/protobuf` | The Protocol Buffers encoding that the generated code uses (`@bufbuild/protobuf/wire`). |

The code made from [proto/mascc/v1](../../proto/mascc/v1) (and [proto/mascc/board/v1](../../proto/mascc/board/v1), for `mascc/board`) is in `src/gen` and is committed. Its generators are development dependencies only: `ts-proto` (the generator) and `@bufbuild/buf` (it runs the generator, and includes the Protocol Buffers well-known types). Why ts-proto and not `@bufbuild/protobuf` with `protoc-gen-es`: ts-proto writes clients for `@grpc/grpc-js` directly (`MasccClient`), with plain interfaces for the messages. `protoc-gen-es` writes no grpc-js clients; its own transport is Connect, which would replace `@grpc/grpc-js` with two other packages.

## Quick start

```ts
import { open } from 'mascc';

const m = await open('/path/to/repo');                        // finds or starts `mascc serve`
const reporter = await m.begin({ workspace: '/path/to/repo-wt-b', agent: 'reporter' });

await reporter.observe({ kind: 'read', path: 'src/geometry.py' });

// Pull: what invalidates this agent's work now (what interrupts).
const warnings = await reporter.invalidations();
console.log(m.format(warnings));                             // the text block the hooks show an agent
// At the agent's natural break (a commit, a passing test run, the end of its turn): also the digest, such as
// changes to what it only read (spec/policy.md "Signals").
const digest = await reporter.invalidations({ digest: true });

// Or push: the server tells this client when a warning is queued; what interrupts is delivered.
m.on('invalidate', (w, txn) => console.log(txn.agent, w.text));
m.on('error', (e) => console.error(e));

const result = await reporter.commit();                       // lands it, as `mascc land` does
console.log(result.result, result.blocking);
await m.close();
```

The full example is [examples/two-agents.ts](examples/two-agents.ts), the same example as [examples/two_agents.rs](../../examples/two_agents.rs). Two scripted agents work in two workspaces (of the kind `git-worktree`) of a temporary repository. The refactorer changes the signature of `area()`. The reporter has read `area()` and calls it, so it is warned, and its landing is rejected. Run it with `npm run example` (with `MASCC_BIN` set if `mascc` is not on your PATH). Its output is the same as the Rust example's output, line for line (a test checks this).

## How it connects

1. `open(repoDir)` runs `mascc store path --json` in the repository. Its answer says where the state directory is (`dir`), whether mascc is enabled (`enabled`), and where the server listens (`grpcSocket`, `<state dir>/grpc.sock`). The address is decided in one place (`src/address.ts`). A coordinator on another machine (the `server`, `token` and `ca` options of `open`, else `MASCC_SERVER`, `MASCC_TOKEN`, `MASCC_CA`, else what a clone joined with `mascc workspace join` names) is reached over TCP with TLS and a bearer token instead, and nothing else changes. A coordinator named by an IP address (`127.0.0.1:7457`) is sent the TLS server name `localhost`, and its certificate is checked against the IP address: grpc-js would send the address as the server name, which Node only warns about (DEP0123) but Bun 1.3.13 and later refuse with an exception (`ERR_INVALID_ARG_VALUE`, "Setting the TLS ServerName to an IP address is not permitted"), before any connection is made. `mascc serve` does not read the server name.
2. If mascc is not enabled for the repository yet, `open` runs `mascc setup --no-hooks` (unless `create: false`, which fails with code `not-enabled`).
3. It connects to the socket and calls `Open` with the connection's options (`repo`, `policy`, `policyFiles`). `Open` checks them: an invalid policy fails here, with `PolicyError`. Every later call carries the same options (in the metadata entry `mascc-options-bin`), so the server keeps nothing about the connection.
4. If no server answers, it starts `mascc serve --exit-with <this process's pid>` in the repository, detached, and waits up to `startTimeoutMs` (5 s) for the socket to answer `Open`. The server's stderr goes to `<state dir>/serve.log`. The exit code of `mascc serve` says what happened: 3 means that another server already serves the store (another process started one at the same time), and this client uses that server; 4 means that mascc is not enabled for the repository (code `not-enabled`); 1 or 2 is an error (code `connection`, see serve.log). With `autoStart: false`, `open` fails with code `connection` instead of starting a server.
5. The server lives as long as the process that started it. Other processes can use it too.

When the connection drops (the server exited, or was killed), the client connects again, starts a server again if needed, and calls `Open` again. Transactions need nothing: a transaction handle is valid on any connection and after a server restart, so there is no new `begin`. The automatic leases are kept alive at once on the new connection, and granted again if the server does not know them (a new server has no leases). The watch starts again from the last revision it saw. If the server no longer has the events since that revision (`compacted`), the client watches from the oldest revision the server keeps (`compactRevision`) and reads the invalidations of every transaction again. A connection that stops being ready counts as lost, even if no call failed (grpc-js may connect to a new server by itself). While the client has a watch or a lease, it reconnects at once, in the background. Otherwise it reconnects at the next call.

A call that was never sent (there was no connection) is sent on the new connection, whatever it does. A call that was in flight when the connection dropped:

- is sent once more if it only reads, or may safely be done twice: `begin`, `invalidations`, `validate`, `lease`, `revision`, `status`, `state`, `leaseKeepalive` (and `Open`, and the watch, from where it was), and `commit`: a work lands once, and a landing asked for again answers the landing that was done, `result: 'landed'` with `alreadyLanded: { by, at, commit }` (spec/sdk.md "Landing work twice");
- fails with code `connection` (and `e.data.lost` true) if it writes: `observe`, `read` (it records a dirty read, so it counts as a write), `sync`, `prepare`, `abort`, `leaseGrant`, `leaseRevoke`, and a `commit` lost a second time. The server may have done it already, so the client does not send it again. Check the state (for example with `validate()` or `lease()`) before you try again; for `commit`, call it again: it answers whether the work landed.

**Landing work twice.** `commit()` of work that landed already (its first answer was lost, another process landed it, or mascc landed it itself at the end of the agent's turn under `automation.landing: on-turn`) is answered with that landing: `result: 'landed'`, `alreadyLanded: { by, at, commit }` (`by`: `commit()`, `mascc land`, or `mascc's automatic landing (automation.landing: on-turn)`), nothing done now. While mascc's own landing of the work runs, `commit()` waits for it. New commits since that landing are new work: they land.

These are the same rules as the Python SDK's.

A call does not keep Node's event loop alive once it is answered, and neither do the timers of leases and reconnecting. A script ends when its work is done, even if you forget `close()` (but call it: it revokes the leases). The exception is the watch: while there is an `invalidate` listener, its open stream keeps the event loop alive. Call `close()`, or remove the listener with `off()`, to let the script end.

### Leases

Each session that begins a transaction here gets a server lease (`leaseTtl`, 60 s), which the client keeps alive with `LeaseKeepAlive` about every third of the TTL. Besides `LeaseKeepAlive`, only calls that are work in a transaction renew a session's lease: `observe`, `read`, `sync`, `prepare`, `commit`, `abort`. Calls that only look do not: `begin`, `invalidations`, `validate`, `lease`, the watch, `status`, `revision` (spec/grpc.md, "Leases"). So a harness that only polls for warnings does not keep a dead agent's lease alive. `close()` revokes the leases the client granted itself: their sessions' open transactions expire at once (they stay open, and `commit()` still lands them). Leases you grant with `leaseGrant` are yours: the client does not keep them alive, grant them again or revoke them.

## API

All methods return promises, except `format`, `on` and `off`.

### `open(repoDir, options?) → Promise<Mascc>`

| Option | Default | Meaning |
|---|---|---|
| `policy` | none | A policy object (the shape of `.mascc/policy.json`, whole or in part), put on top of the policy files. Checked by `open`: an invalid one fails with `PolicyError`. |
| `policyFiles` | `true` | Read `.mascc/policy.json` and the local policy. |
| `create` | `true` | Enable mascc for the repository if it is not enabled yet (`mascc setup --no-hooks`). |
| `mascc` | `MASCC_BIN`, else `mascc` | The mascc program. |
| `autoStart` | `true` | Start `mascc serve` when no server answers. |
| `startTimeoutMs` | `5000` | How long to wait for a server that this client started. |
| `leaseTtl` | `60` | The TTL in seconds of the server lease that each session gets at `begin`. `0` or `null`: no automatic leases. |
| `env` | `process.env` | The environment of the mascc processes this client starts. |
| `pollMs` | | Ignored (invalidations are pushed). Accepted so that older code still compiles. |
| `signals` | | A `WarningFilter { paths, names, kinds }`: the server filters its `invalidate` events and `invalidations()` by it, before it sends anything. |

### `Mascc`

| Member | Result | Meaning |
|---|---|---|
| `begin({ workspace, agent?, task?, session?, owner? })` | `Transaction` | Starts, or continues, the transaction of one workspace. `workspace` is a `Workspace`, a workspace id (`ws-` and 16 hexadecimal digits), or a path: any other string is a directory inside a `git-worktree` workspace (relative paths are from the current directory). It writes nothing until the first observation. With automatic leases, the session gets a server lease, kept alive while the `Mascc` is open. Without `session`, the server makes one per workspace. `owner`: the person the session works for (local mode): sessions of one owner in one workspace are one party, and other users' warnings name the owner. |
| `workspaces.register(kind, locator, owner?)` | `Workspace` | Tells mascc about a workspace that your harness made itself, and returns it with its id. `kind` is `git-worktree` (any other kind fails with code `unsupported` in this version), and `locator` is a directory inside it. `owner`: who it is for (an agent session's id). |
| `workspaces.list()` | `Workspace[]` | The workspaces that mascc knows. |
| `on('invalidate', fn(w, txn))` | `this` | Push. The client watches the server's `invalidate` events. For each event about one of its transactions, it calls `txn.invalidations()` and passes each warning to `fn`, with the same `Transaction` object that `begin` returned. The warnings then count as delivered. |
| `on('ready', fn(e, txn))` | `this` | Push. The client watches the server's `ready_to_land` events (`automation.lander: harness`: a readiness check found the work ready to land, once per state) and passes each to `fn` (`e.txn`, `e.detail`: `{ target, tip, targetTip, branch, checksSkipped }`), with the `Transaction` begun here that it is about, if any. It reads no invalidations. |
| `on('unprepared', fn(e, txn))` | `this` | Push. The server's `unprepare` events: a write put a prepared transaction back to active, so a review prepared before is void (`e.txn`, `e.detail`: `{ reason, callId }`). With `automation.lander: harness` the agent is not told; prepare again when the work is ready. |
| `on('error', fn(err))` | `this` | Errors of background work: the watch, keeping leases alive, reconnecting, and an automatic sync in `observe`. Without an error listener, `observe` throws its automatic sync's error, and background errors are written to stderr. |
| `events({ since?, kinds?, txn?, task?, owner?, workspace?, attention?, coalesceMs?, buffer?, as?, resume? })` | `EventStream` | The repository's event stream ([docs/events.md](../../docs/events.md), spec/grpc.md "Events"): an async iterator of plain objects (`revision`, `kind`, `ts`, `work`, and the kind's fields, as `mascc events --json` prints them), replayed from `since`, then live; from now without it (from the store's revision when the stream opens: no event after that is lost, even to a connection dropped before the first one). `state` events are sent only when `kinds` names `state`. `stream.revision` is where to resume; `break` or `return()` ends it. A `gap` (a slow reader) is yielded as `{ kind: 'gap', resumeFrom }` and resumed from there, as a dropped connection is, unless `resume: false`. An unknown kind: the iterator throws `invalid`. |
| `on('landed', fn(e))` | `this` | And `begun`, `ended`, `read`, `wrote`, `synced`, `warned`, `invalidated`, `landing`, `rejected`, `deferred`, `policy`, `state`: each new event of that kind on the event stream, of every work, from now on. One subscription serves every such listener, and asks for their kinds (so `on('state')` gets the opt-in `state` events: `e.state` is a `WorkState`). (`on('ready')` stays the harness lander's `ready_to_land`, above; the stream's `ready` is in `events()`.) |
| `off(event, fn)` | `this` | Removes a listener. With no `invalidate` listener left, the watch ends; with no stream listener left, the subscription ends. |
| `revision()` | `number` | The store's revision. |
| `state({ work?, level?, as? })` | `WorkState[]` | Where works stand against their target (spec/grpc.md "State"), as `mascc state --json` prints them: `behind` (with the landing each commit came from), `ahead`, `fits`, `landing`, `lander`, `asOf`, `unknown`. `work`: a transaction id (`'12'`), a workspace (id or name), a branch or a task; absent: every open work. `level`: `inner` or `outer`. A bad level, or no such work: `invalid`. |
| `hook(payload, { agent?, owner?, task?, workspace?, sync?, harness?, cwd? })` | `HookResult` | A harness's hook payload (Claude Code's or Codex's hook input) run by the server as `mascc hook` would, with this identity instead of an environment: no process per event, one server for every agent and user. `{ exit, stdout, stderr, output }` (`output`: the JSON the hook prints, e.g. `hookSpecificOutput.additionalContext`). About 1.4 ms (median) against 4.7 ms for a `mascc hook` process (spec/grpc.md). |
| `endTurn(cwd, session, options?)` | `HookResult` | The `Stop` event of `session` at `cwd`, through `hook`: the end of a turn for a harness that runs no hooks (with `automation.landing: on-turn` it lands). |
| `status()` | `ServerStatus` | The server's `Status`: its version, hook events served, watches, events kept, its leases, calls served (`grpcCalls`), open connections (`connections`, and `grpcConnections`, the same number; this client's among them). |
| `format(warnings)` | `string` | The text block the hooks put in the agent's context (`''` for no warnings). |
| `leaseGrant(session, ttl?)`, `leaseKeepalive(lease)`, `leaseRevoke(lease)` | | The server's leases, if you manage them yourself (see Leases). `leaseRevoke` expires the session's open transactions at once (they are not aborted). |
| `sessionLeases` | `Map` | The automatic leases, by session. |
| `server` | `Hello` | What the server said when the connection opened (`Open`): `server`, `version`, `store`, `pid`, `revision`. |
| `close()` | | Revokes the automatic leases (their transactions expire: they stay open and can still land), ends the watch and closes the connection. Safe to call twice. After it, every call fails with code `closed`. It does not stop a server that the client started (that server exits with this process). |

### `Workspace`

A workspace is an isolated copy of the repository, where one piece of work happens. Each workspace has a kind. The only kind in this version is `git-worktree`: a directory that `git worktree add` made. Fields: `id` (`ws-` and 16 hexadecimal digits; stable, and never a path), `repository`, `kind`, `machine` (the machine it is on), and `locator` (where it is, in its kind's terms: for `git-worktree`, its root directory). Other results name a workspace by its locator: `from.workspace` in a warning, `work.workspace` in an uncommitted read, `other.workspace` in a finding.

### `Transaction`

Fields: `workspaceId` (the id of its workspace), `session`, `agent`, `task`, and `id` (the id of the workspace's open transaction as last seen; `null` before the first observation).

| Method | Result | Meaning |
|---|---|---|
| `observe(o)` | `{ txn, sync? }` | Records one thing the agent did: `{ kind: 'read', path, lines?, content?, versionBefore? }`, `{ kind: 'write', path, before?, after?, lines?, oldLines?, versionBefore?, versionAfter?, tool? }` (`before: null`: the write created the file; `after: null`: it deleted it), or `{ kind: 'search', pattern, matches, path?, glob? }`. |
| `invalidations({ filter?, digest?, silent? })` | `Warnings` | What other transactions changed that this one read or calls, most severe first. Each is returned once. `Warnings` is an array of `Warning`, with `more`, `asOf`, `held` and `noCommands` (true with `automation.lander: harness`: the texts name no mascc command, and `format()` adds none). `filter`: a `WarningFilter { paths, names, kinds }` (default: `open`'s `signals`); the server sends only the warnings that match and keeps the others queued. `digest`, `silent`: also the warnings the policy holds at those delivery levels (`signals.delivery`). |
| `read(target, { isolation: 'read-uncommitted' })` | `UncommittedRead` | Other transactions' uncommitted code for a file or a symbol. |
| `sync()` | `SyncResult` | Merges the target into the workspace now, if it is safe: `{ result: 'merged', … }` or `{ result: 'skipped', reason, … }`. |
| `validate({ target?, live? })` | `Finding[]` | Would it land? |
| `commit({ target?, force?, dryRun?, accept?, maxAttempts?, noDefer?, expect? })` | `LandResult` | Lands it, as `mascc land` does. A rejection is a result, not an error. `summary` is one sentence about what happened (for a rejection, its main reason) that you can show a person as it is. `expect: { targetTip?, revision? }` is a compare-and-swap: if the target's tip or the store's revision is not the expected one any more, it fails with code `conflict` and nothing changes (`maxAttempts` is ignored then: one attempt, from the expected tip). |
| `prepare({ target? })` | `PrepareResult` | Two-phase commit's prepare. `base` and `revision` are what `commit({ expect: { targetTip: base, revision } })` compares. |
| `abort({ reason?, redo? })` | `AbortResult` | Aborts the transaction. |
| `lease()` | `Lease \| null` | The store lease of the workspace's open transaction: `{ state, expiresAt, renewedAt }`. Asking does not count as activity. |

The result types have the field names of the wire (the proto3 JSON names of mascc.v1, camelCase), and the same shapes as before the move to gRPC: line ranges are `[start, end]`, a sync result has `result: 'merged' | 'skipped'`, an observation has `kind`, the closed sets are the old strings (`'would-land'`, `'not_clean'`, `'active'`), and a field the server leaves out is `null` where the type says `| null`. `src/wire.ts` converts. A field that a newer server adds is ignored (never an error) until the generated code is made again.

### Errors

Every error is a `MasccError` with a `code`:

- the SDK codes of spec/sdk.md: `not-a-repository`, `not-enabled`, `not-a-workspace`, `no-target`, `no-transaction`, `closed`, `uncommitted-off`, `unsupported`;
- the service's codes: `conflict` (with `target`, `targetTip` and `revision`: the current values), `lease-expired`, `compacted` (with `compactRevision`), `invalid`, `internal`;
- `policy`: an invalid policy, thrown as `PolicyError` (a subclass of `MasccError`);
- `connection`: no server answers and none could be started, the mascc program is missing, or the connection was lost while a request that writes was in flight (`e.data.lost` is true).

The error comes from the details of the gRPC status (spec/grpc.md, "Errors"; a `google.rpc.Status`, decoded with the code generated from proto/google/rpc/status.proto), and the client acts on its mascc code, never on the gRPC status code. Its other fields are in `e.data` (`revision` is always there: the store's revision when the call failed).

## The board (`mascc/board`)

The board service is `mascc board serve` ([spec/board.md](../../spec/board.md)). This client follows the spec and the wire definition ([proto/mascc/board/v1](../../proto/mascc/board/v1)), and its tests run against a fake service and against `mascc board serve` itself.

The board is a separate module of this package: `import { connect } from 'mascc/board'`. It imports nothing of the stig API (`mascc`, the `m` object, `mascc.v1`), and the stig API imports nothing of it. It does not need a git repository, a mascc state directory, a stig server or the `mascc` program. It needs only a board service to talk to. A board belongs to a project, not to a repository.

```ts
import { connect } from 'mascc/board';

const board = await connect('unix:/home/ada/.mascc/boards/demo/board.sock', undefined, { profile: 'fx' });
const { item } = await board.post('dev', { kind: 'ask', to: 'ada', text: 'Which port does the API listen on?' });

// Claim the oldest ready task in dev/, renew it while the work runs, and complete it with the result.
await board.tasks.run({ readyIn: 'dev/' }, async ({ task, signal }) => doTheWork(task, signal)); // signal aborts if the claim is lost

for await (const e of board.events(item.id, { threads: [item.id] })) {
  if (e.type === 'mascc.board.item.posted.v1') console.log(e.item?.text);
}
board.close();
```

### Connecting

`connect(address, token?, options?) → Promise<Board>` takes one of two kinds of address. `unix:<path>` is the socket of `mascc board serve`, and the socket's file mode is the authentication. `<host>:<port>` (or `https://<host>:<port>`) goes over TCP with TLS. A token is sent with every call as `authorization: Bearer <token>`. The options are `project`, `board`, `profile` (the name an agent writes under) and `client`. They are sent with every call in the `mascc-board-options-bin` metadata entry. `ca` is the PEM, or a path to it, that the server's certificate must be signed by. `idempotencyKey` is a function that makes keys. `connect` calls `Open`, and `board.hello` holds the answer: the server, the caller as an actor with a tier, the limits, the parts the server has built, and the current cursor.

### Calls

The results use the proto3 JSON names (camelCase). The closed sets are the spec's words: `'ask'`, `'input_required'`, `'agent'`. A value this client does not know comes through as `'unknown'`, and an absent field is `null`. Every result of a call also has `revision`, `cursor` and `replayed`. An actor can be named as a string: `'ada'`, or `'fx via ada'`.

| Part | Calls |
|---|---|
| Items | `post(channel, draft, { idempotencyKey, after, causedBy })`, `reply(to, draft, …)`, `edit(item, change)`, `delete(item)`, `react(item, reaction, { remove })`, `label(item, { set, unset, expect, ifRevision })`, `read({ channel } \| { thread }, { after, before, limit, fromStart, labels, refs, authors, kinds })`, `threads(channel, { before, limit, labels, refs, authors, kinds, taskStates })` (a page; `next` is the `before` of the page after it; the filters, spec/board.md §8.6, apply to each thread's root), `get(id)` (one item: a root, a reply or a task), `channels(prefix)` |
| Tasks (`board.tasks`) | `create`, `plan(channel, { key: draft }, edges)`, `list`, `ready`, `claim(task \| { readyIn, labels, waitMs })`, `renew`, `release`, `block(task, ask)`, `unblock`, `complete(task, result)`, `fail`, `cancel`, `assign`, `link(from, to, type)`, `unlink`, `run(task, fn)` |
| Schemas (`board.schemas`) | `register(name, version, document)`, `get(name, version?)`, `list(prefix)` |
| The board | `deleteBoard()`: this connection's board with everything in it (spec/board.md §2.12; `manage`); `deleted` false when there was nothing to delete. Streams on it give `mascc.board.board.deleted.v1`, then end with `NotFoundError` (reason `board`) |
| Grants (`board.grants`) | `list`, `put`, `delete`, `explain(principal, channel, verb)` |
| Attention | `inbox({ budgetBytes, dueOnly })` (with `following`: the followed threads that have unread items), `ack({ wakes, readCursors, readAllTo })`, `markRead(thread, cursor?)`, `follow(thread)`, `unfollow(thread)` (read state and following per thread, spec/board.md §7.4; `threads()` gives each thread's `unread` and `following`), `presence('active' \| 'idle' \| 'gone', session?)` |
| The log | `events(cursor?, filter?)`, an async iterator; `wait(filter, cursor?, timeoutMs?)`. The filter (both): `channels`, `threads`, `types`, `toMe`, `labels`, `taskStates`, `actors`, `authors`, `kinds` |

- **Idempotency keys.** Every call that creates something (post, reply, task create and plan, claim, block, link, schema, grant) gets a new random key unless you pass `idempotencyKey`. A call whose answer was lost on the way back is sent again once, with the same key. The server then answers it again without writing anything twice (spec/board.md §4.1). A write without a key (edit, label, complete, …) is not sent again: it fails with `UnavailableError` and `lost: true`.
- **Fencing tokens.** `tasks.claim` returns the claim with its `token`, and the Board keeps that token for the task. The claimant's writes send it automatically: `renew`, `release`, `block`, `unblock`, `complete`, `fail`, and a `reply` whose `to` is the task's id. The Board forgets the token when the claim is released or settled, or when a call fails with `ClaimLostError`. `claimToken` overrides it for one call. `claimToken: null` sends no token, which settles the task as its owner. `board.claim(task)` and `board.claims` show the claims held.
- **`tasks.run(task, fn)`** claims the task, renews the claim every `renewAfterMs` that the server gives (never by comparing clocks), and settles by fn's outcome. A returned value completes the task: a string becomes its text, and an object with `text`, `data` or `refs` becomes its result. If fn throws, run fails the task with the error's message and throws the error again. If a renewal is answered with claim-lost, `ctx.signal` aborts and run settles nothing; once fn returns, run rejects with the `ClaimLostError`. `ctx.progress(text, phase?)` reports progress at once. If a renewal gets no answer, run tries again sooner.
- **`events(cursor)`** yields `BoardEvent`s and keeps its place, which you can read as `stream.cursor`. If the connection is lost, or the server sends `gap`, the stream opens again from the last cursor, so no event comes twice and none is missed. A server error such as `CompactedError` ends the loop with that error. `stream.close()`, or a `break`, stops the stream. Without a cursor the stream first asks the board's position (`Open`'s cursor, the log's end then) and streams from it. Every event after that position comes, even if the connection drops before the first one. `await stream.started` (the cursor it started at) before a write whose events it must see.
- **`wait(filter, cursor, timeoutMs)`** returns `{ events, cursor, timedOut }`. Call it again from the returned `cursor`. A long-poll that the transport drops is sent again with the same cursor.
- **Filters.** An event matches when it matches every list that is not empty. `authors` (actor names, `'fx via ada'`) and `kinds` (an item kind, `'message'` or `'task'`, or a message kind, `'ask'`) select item events by the item's author and kind; `actors` selects events about an actor (wakes, presence, claims).

### Minting tokens

A host system that holds a project's key (a web app, a relay between the board and its agents) mints the tokens of its people and agent runs in process, the tokens `mascc board token` mints (spec/board.md §9.6), byte for byte: `mascc board serve --listen` accepts them, and tokens mascc mints verify here. Ed25519 comes from `node:crypto`, under Node and Bun alike; there is no other dependency. Keep the key on the server side: never in a browser or a sandbox.

```ts
import { connect, SigningKey, Keyring, addKey } from 'mascc/board';

const key = SigningKey.load('/home/ada/.mascc/boards/demo/signing-key.json');   // made by `mascc board serve --key-init`
const { token, expiresAt } = key.mint({ principal: 'ada', profile: 'fx', caps: 'dev/=read,post;*=read', ttl: 3600 });
const run = key.narrow(token, { caps: 'dev/parser/=read,post', ttl: 600 });  // never wider or longer-lived than its parent
const sandbox = key.mint({ principal: 'ada', profile: 'fx', boards: ['wb-7'], ttl: 600 });  // the board wb-7 only
const board = await connect('board.example:7443', run.token);

const v = Keyring.load('/home/ada/.mascc/boards/demo/keys.json').verify(token); // what it allows: v.caps, v.actor, v.claims
```

- **`SigningKey`**: `generate(tenant, scope?)` (a random seed and a 16-hex-digit id; the scope defaults to `allScope()`: every capability, any principal, 12 hours), `fromSeed(id, tenant, scope, seed)`, `load(path)` and `save(path)` (the key file, `{ id, tenant, scope, seed }`, mode 0600, as `--key-init` writes it), `record()` (the public part), `seed()`. A local server's tenant is `{ org: 'local', project: '<project>' }`.
- **`key.mint({ principal, profile?, caps?, boards?, ttl, ext? }, at?)`** → `{ token, claims, expiresAt }`. `principal` is `person:<name>`, `service:<name>`, or a bare name for a person. `caps` is a capability map, `{ 'dev/': 'read,post' }` or its CLI form `'dev/=read,post'`; absent, the key's. The token's map is the one asked for intersected with the key's. `boards` limits the token to those boards of the project (`claims.brd`; absent: every board): the board refuses it on any other with `forbidden` reason `board`, so a sandbox can be given a token for its own board only; `tokenAllowsBoard(verifiedOrClaims, name)` says whether a token is for a board. `ext` carries the host's own identities for the holder (an attempt, a session). A principal the key may not mint for, a lifetime of 0 or over the key's `max_ttl`, a map that meets nothing, or an empty `boards`, throws a `TokenError` with mascc-identity's `code` (`principal_not_allowed`, `malformed`, `lifetime_too_long`, `no_capabilities`, `no_boards`).
- **`key.narrow(parent, { caps?, boards?, profile?, ttl }, at?)`** mints a child of a token of this key (the token, which it verifies first, or a `Verified`): the parent's map intersected with `caps`, the parent's boards intersected with `boards` (`no_boards` if none is left), expiring no later than the parent, the same principal and `ext`, and the parent's profile (one may be given only when the parent has none: `profile_change`).
- **`Keyring`**: `new Keyring({ skew? })` (default 30 s) or `Keyring.load(keysFile)`; `add(record)`, `remove(id)`, `verify(token, at?)` → `{ key, claims, caps, keyCaps, actor }`, checking as the board does: the signature, the tenant, the principal and lifetime against the key's scope, the expiry with the skew allowance; `caps` is the token's map intersected with the key's. Refusals are `TokenError`s (`expired`, `bad_signature`, `unknown_key`, …).
- **`addKey(keysFile, record)`** gives a host system's own key to the board: it adds the record to the server's keys file (mode 0600), replacing one of the same id, and the server reads the file again when it changes. Give such a key a narrower scope (`{ caps, principals, max_ttl }`): the board bounds its tokens by the scope in its keys file. `readKeys(path)` reads that file.
- **Capability maps**: `parseCapabilities('dev/=read,post')`, `intersectCapabilities(a, b)`, `capabilitiesWithin(a, b)`, `capabilitiesAllow(caps, channel, verb)`.

Their tests: `test/token.test.ts` checks minting, narrowing, expiry, tampering, capability maps and the key files without mascc, and the test vector of spec/board.md §9.6, which mascc-identity checks too; `test/token-live.test.ts` starts `mascc board serve --listen 127.0.0.1:0` with its own certificate and key (`--tls-init --key-init`) and checks that tokens minted here are accepted, that one `mascc board token` mints verifies and narrows here, that a host system's key added to the keys file is accepted within its scope, that a token for one board (minted here or with `mascc board token --board`) opens that board and is refused on the others, and that expired, unknown and other projects' tokens are refused. Both run under Node and Bun in `npm test`.

### Errors

A failed call throws a `BoardError` subclass for its code: `InvalidError`, `NotFoundError`, `ConflictError`, `ClaimLostError`, `NotClaimableError`, `WrongStateError`, `TerminalError`, `CycleError`, `CompactedError`, `UnauthenticatedError`, `ForbiddenError`, `ExhaustedError`, `UnsupportedError`, `UnavailableError` and `InternalError`. Each one carries `code`, `reason` (the spec's finer cause, such as `'revision'` or `'taken'`), `next` (the step to take next, in one sentence), `revision`, and the fields of its code: `currentRevision`, `newer`, `labels`, `holder`, `state`, `path`, `oldestCursor`, `verb`/`channel`/`decidedBy`, `retryAfterMs`. A code this client does not know becomes an `InternalError`, with the code in `serverCode`. A status that has no board error comes from the transport and is thrown as `UnavailableError` with reason `'transport'`. Its `lost` is true when the call was sent and may have been done.

### Tests

`test/board.test.ts` runs against a fake service in the same process (`test/board-fake.ts`, made from the generated service). It covers the client's own logic: the options and the token, idempotency keys, retries after a lost answer, token attachment, run's renewal timing and settling, events resuming after a lost connection or a gap, wait, and the mapping of errors. It also checks that the board and the stig code import nothing of each other. `test/board-live.test.ts` runs against a real board service and makes every call of the client: items, labels, schemas and typed data, tasks with fenced claims (expiry on the server's test clock among them), `run`, the inbox, acknowledgements, presence, `wait` with each filter, grants, and an event stream that resumes across a restart of the server. It is part of `npm test`: it starts `mascc board serve --project sdk-ts --test` itself, in a temporary directory, with the program `MASCC_BIN` names, else this checkout's `target/release/mascc`, when that program has `board serve`. With `MASCC_BOARD_ADDR` it uses that server instead (`MASCC_BOARD_TOKEN` and `MASCC_BOARD_CA` when given), and skips the test that restarts the server. With neither, it is one skipped test whose reason says why.

## Differences from the other SDKs

From the Python SDK (sdk/python): the same rules for connecting, reconnecting, retrying, leases and `close()`, and the same results (Python's names are snake_case, and its closed sets are enums). The differences are of the language: Python has a synchronous API and an asyncio API, and runs its background work on threads; this client is promises and events on Node's event loop.

From the Rust SDK (crates/stig/sdk):

- Async, with events. Rust is synchronous and polls every `poll_ms` for `on_invalidate`; this client is pushed by the server's `Watch`.
- The Rust client (`mascc_stig_sdk::client::open`) uses the store in its own process when no server answers within 50 ms. This client never opens the store: it starts a server instead (or fails, with `autoStart: false`). It also waits longer than 50 ms for an answer.
- The Rust client does not reconnect, and does not grant server leases. This client reconnects and keeps a server lease per session while it is open.
- Rust's `open` with `create: true` enables mascc in process; this client runs `mascc setup --no-hooks`. The Rust client backend needs an enabled repository.
- `Warnings` is an array (with `more` and `asOf`), not a struct; closed sets (`LandOutcome`, `SyncSkipReason`, the lease state) are string unions, not enums.
- `PrepareResult` and `AbortResult` call the transaction's id `txnId`, as the wire does; Rust calls it `id`.
- `observe` returns the server's answer (`txn`, `sync`); Rust returns nothing.

## Development

```
npm install
npm run generate     # makes src/gen again from ../../proto (buf with ts-proto; buf.gen.yaml)
npm run typecheck    # tsc --noEmit, strict
npm test             # npm run test:node, then npm run test:bun
npm run test:node    # builds, then runs node --test on dist/test/*.test.js
npm run test:bun     # builds, then runs bun test on each dist/test/*.test.js, each file in its own process
```

The tests run under Node and under Bun (a product embeds this SDK in Bun 1.3.6; they pass under 1.3.6 and 1.4.5): Bun's
`node:net`, `node:http2` and `node:child_process` differ from Node's in ways that matter to this client (an empty
HTTP/2 DATA frame with every call; no TLS connection to an IP address from Bun 1.3.13, `test/tls.test.ts`). Under Bun each test file runs in its own process, as
under `node --test`, since the tests set their process's environment.

Do not edit `src/gen` by hand. After a change to proto/, run `npm run generate` and commit the result: `test/generated.test.ts` generates the code again into a temporary directory and fails if `src/gen` differs.

`test/unit.test.ts` runs without mascc: the conversions, the error detail, and the connection rules against a fake gRPC server made from the generated service definition. The other tests run a real `mascc serve`: the program named by `MASCC_BIN`, else this checkout's `target/release/mascc` (`cargo build --release -p mascc-cli`). Each test builds a sandbox repository in a temporary directory, with its own `HOME` and `MASCC_HOME` and `GIT_CEILING_DIRECTORIES` set, so nothing touches a real repository. The example test also compares with the Rust example's binary when it is built (`cargo build --release -p mascc-stig-sdk --example two_agents`).

## What a warning carries

`Warning.text` is the sentence and its code lines. `Warning.envelope` (absent for a warning about this work's own state) says what a diff cannot: `who` (agent, user, workspace, branch), `why` (`task`, `commitMessage`), `state` (`uncommitted`, `committed`, `landed`, `dropped`) and `active`, `whyYou` (the reads and written lines it touches), `order` (`relation`: `after-write`, what it built is stale; `after-read`, what it looked at changed; …), `merged`, `blocksLanding` and `todo`. `Warning.hunks` are the parts of the change that concern this work (`{ path, header, lines }`), and `moreHunks` how many more there are. `delivery` is `interrupt`, `digest` or `silent`. `formatWarnings(warnings)` renders all of it as the hooks do (spec/hooks.md "Warning delivery").
