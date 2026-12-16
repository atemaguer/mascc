# The SDKs: mascc from your own code

Use mascc (Multi-agent System Concurrency and Coordination) from your application. Your runtime starts agents and gives them tools. Choose the client that matches what they need to share.

| Need | Client | Connection |
| --- | --- | --- |
| Assign tasks, ask questions or record decisions | [Python](#the-board-in-python) or [TypeScript](#the-board-in-typescript) board client | An existing board service. No Git repository required. |
| Track changes to shared files and validate work | stig in [Python](#python) or [TypeScript](#typescript) | `mascc serve` for a Git repository |
| Embed the same stig operations in a Rust application | [Rust library](#example) | In process or through a server |

For example, a report writer can claim a draft on the board. If its sources are in Git, your application can also report reads of `sales.csv` and writes to `summary.md` to stig. If the figures change, give the writer the warning and let it decide whether to revise the draft.

## Choose a lifecycle

For the board, create a task, claim it, renew the claim while working and settle it with the current token. For stig, begin a transaction in a workspace, observe accesses, validate, optionally prepare and then commit or abort. An SDK `commit` corresponds to `mascc land`. Commit the files in git first. A host that integrates elsewhere follows [the external landing protocol](host-managed-checkouts.md).

For example, a host can map board task `reports-42` to a stable stig task key. Keep that key when a replacement agent starts a new session. A workspace identifies the checkout or attachment. A transaction identifies the work. A claim token belongs to one claim and changes on reassignment. Check the current holder before acting on a delayed result. Neither service settles the other service's work.

### Reading state

TypeScript returns `WorkState[]`. Python's synchronous and asynchronous `state()` return dictionaries annotated with `mascc.state.WorkState`. In Rust use `m.typed_state(&StateOptions::default())?` for typed rows, or `m.state(...)` for raw JSON. Treat a missing distance as unknown. When `private` includes `ahead` or `fits`, access was withheld. Check `landing.status` and `lander.by` separately. Accept future status strings and additional fields. See the [wire schema](../spec/schemas/state.json).

## Example

This Rust example uses coding agents. Add `mascc-stig-sdk` to your application’s `Cargo.toml` as a path or Git dependency, for example `mascc-stig-sdk = { path = "…/mascc/crates/stig/sdk" }`. The calls are synchronous. You can share `Mascc` and `Transaction` between threads. Hooks and CLI commands use the same store.

The example in [examples/two_agents.rs](../examples/two_agents.rs) runs two scripted "agents" in two workspaces of a temporary repository. The refactorer changes the signature of `area()`. The reporter has read `area()` and calls it. This is the part that uses mascc (the full file also creates the repository and makes the git commits):

```rust
use mascc_stig_sdk::{open, BeginOptions, LandOptions, OpenOptions, ReadObservation, WriteObservation};

let m = open(&repo, OpenOptions::default())?;
let refactorer = m.begin(BeginOptions::new(&refactorer_dir).agent("refactorer").task("add-units"))?;
let reporter = m.begin(BeginOptions::new(&reporter_dir).agent("reporter").task("summary"))?;

// The reporter reads area() and writes code that calls it.
reporter.observe(ReadObservation { content: Some(GEOMETRY.into()), ..ReadObservation::new("src/geometry.py") })?;
reporter.observe(WriteObservation { created: true, after: Some(REPORT.into()), ..WriteObservation::new("src/report.py") })?;

// The refactorer changes area()'s signature.
refactorer.observe(WriteObservation { before: Some(GEOMETRY.into()), after: Some(GEOMETRY_V2.into()), ..WriteObservation::new("src/geometry.py") })?;

// Before the reporter's next step, the harness asks what invalidates its reads, and shows the warnings to the agent.
let warnings = reporter.invalidations()?;
println!("{}", m.format(&warnings));

// The refactorer commits first. The reporter's transaction now calls area() with the old signature: its commit is rejected.
let landed = refactorer.commit(&LandOptions::default())?;   // landed.result == LandOutcome::Landed
let rejected = reporter.commit(&LandOptions::default())?;   // LandOutcome::Rejected; rejected.blocking: the findings
m.close()?;
```

Its output (`cargo run -p mascc-stig-sdk --example two_agents`):

```
warning for reporter: high stale_read src/geometry.py area (signature) from refactorer
[mascc] 1 warning about parallel work in this repository:
- [high] src/geometry.py: refactorer (workspace refactorer, branch refactorer) changed the signature of area (added a parameter: unit): `def area(width, height)` → `def area(width, height, unit)` and what it returns: `return width * height` → `return f"{width * height} {unit}"` in their uncommitted work. You call area in src/report.py lines 1–5; account for their change before integrating. Callers must pass unit. [stale_read]
  Now: `def area(width, height, unit)`
  Returns: `return f"{width * height} {unit}"`
  Diff:
    -def area(width, height):
    -    return width * height
    +def area(width, height, unit):
    +    return f"{width * height} {unit}"
  Their work: task "add-units"; last commit "area: add a unit"; committed, still being worked on.
  For you: Your change to src/report.py lines 1–5 and theirs will be combined when both land; check they fit together.
  See their current code: `mascc diff --uncommitted src/geometry.py:area`
refactorer: landed
reporter: rejected: 1 blocking finding (rules at "error")
  high read_version_mismatch src/report.py: src/report.py: `return area(2, 3)` — main: changed the parameters of `area` (now `def area(width, height, unit)`); your line uses `area` as `def area(width, height)`
```

## The calls

Every call returns `Result<_, mascc_stig_sdk::Error>`. An error the harness can act on has a code: `e.code()` is one of `not-a-repository`, `not-enabled`, `not-a-workspace`, `no-target`, `no-transaction`, `closed`, `uncommitted-off`, `unsupported` (`ErrorCode::as_str`). An invalid policy is `Error::Policy` (the message names the file and the key, as the CLI does).

| Call | What it does |
|---|---|
| `open(repo_dir, OpenOptions { policy, policy_files, create, poll_ms })` | Opens mascc for the repository that contains `repo_dir`: the database (it enables mascc for the repository if needed, unless `create: false`), the policy and the parsers. `OpenOptions::default()` reads the policy files, creates, and polls every 500 ms. |
| `m.begin(BeginOptions::new(workspace).agent(..).task(..).session(..))` | Starts, or continues, the transaction of one workspace (a `Transaction`). `workspace` is a `Workspace`, a workspace id, or the path of any directory inside a git worktree. It writes nothing until the first observation (but the workspace's own row). |
| `m.workspaces().register(kind, locator)` | Tells mascc about a workspace your harness made itself, and returns it as a `Workspace` (`id`, `repository`, `kind`, `machine`, `locator`). The kinds are `git-worktree` (the locator is a directory inside the worktree) and `clone` (the locator is the clone's directory; its `origin` must be the repository's shared remote); another kind gives `unsupported`. `register_for(kind, locator, owner)` also says which agent session it is for. |
| `m.workspaces().list()` | The workspaces mascc knows, as `Workspace`s. |
| `txn.observe(ReadObservation { path, lines, content, .. })` | The agent read a file. Without `lines`, the whole file; without `content`, the file as it is on disk. |
| `txn.observe(WriteObservation { path, before, created, after, deleted, tool, .. })` | The agent changed a file. Give `before` (the text before the change; `created: true` for a new file) so that mascc can tell which lines and functions changed. Without `after`, mascc reads the file from disk (`deleted: true`: the write deleted it). |
| `txn.observe(SearchObservation { pattern, matches, path, glob })` | The agent searched (grep; with `glob: true`, a file pattern) and found these files. At commit, mascc checks that the search would still find the same files. |
| `txn.invalidations()` | What other transactions changed that this one read or calls, most severe first, as data (`Warnings`, a list of `Warning`). Each says which read it invalidates (`read`: the path, symbol, and the version read and the new version, when mascc knows them), and carries its `envelope` (whose work, why, its state, the order against your read and write, whether it is in your workspace and blocks your landing, what to do) and the `hunks` that concern this transaction. They count as delivered. `txn.invalidations_with(&InvalidationsOptions { filter, digest, silent })`: only the warnings that match a `WarningFilter { paths, names, kinds }` (the others stay queued), and those the policy holds at the `digest` or `silent` level (`signals.delivery`). |
| `m.format(&warnings)` | The text block that the hooks put in the agent's context. Use it, or show the warnings your own way. |
| `txn.read(path_or_symbol, &ReadOptions::uncommitted())` | Reads other transactions' uncommitted changes for a file or a symbol, before they land (an `UncommittedRead`): who, its state (`uncommitted` or `committed, not landed`), when it last changed, whether its tests last passed, and the text (`peers`), and `text`, what `mascc diff --uncommitted` prints. It is recorded as a dirty read: if the transaction then writes code that uses a symbol read this way, it commits only after the other transaction, and its warnings say when that one changes the symbol again or aborts. Only the isolation `read-uncommitted` is supported for now; any other value fails with code `unsupported`. Fails with code `uncommitted-off` when the policy has `warn.uncommitted: false`. |
| `m.on_invalidate(\|w, txn\| …)` | Push instead of poll: mascc calls you with each new invalidation of a transaction you began. There is no daemon; a thread checks the database every half second (`poll_ms`), and soon after each `observe()`. It returns a `ListenerId`; `m.off(id)` removes it. `m.on_error(\|e\| …)` gets errors from that thread and from an automatic sync. |
| `txn.sync()` | Merges the integration branch into the transaction's workspace now, if it is safe (a clean merge, nothing in progress; uncommitted changes are kept). Returns a `SyncResult`: `Merged { head, landed, adapt, text, … }`, where `adapt` has the changed functions the transaction's code uses, with its lines that still use the old version, and `text` is the sentence for the agent. Or `Skipped { reason, files, detail, text, … }`, where `reason` is `NotClean` (the merge would conflict; `files` has the files, and `text` the advice to merge), `InProgressOp` (a merge, rebase or other git operation is in progress), `Budget`, `Policy` (the main checkout, a checkout on the integration branch, a shared checkout, or `automation.sync: off`), `NoChange` (nothing new), `NotRelevant` or `Failed` (a git step failed; the workspace was restored). With `automation.sync: auto` (the default), `observe()` does this by itself when something that landed concerns the transaction, and `invalidations()` returns the text. Under `advise`, only your call does it. |
| `txn.validate(&ValidateOptions { target, live })` | Would the transaction commit? The conflicts and stale reads that `mascc check` shows, as findings. |
| `txn.commit(&LandOptions { target, force, dry_run, accept, max_attempts, no_defer })` | Validates the transaction and lands it, as `mascc land` does, and returns the result (`LandResult`) with the findings that blocked it. A rejection is a result, not an error. |
| `txn.prepare(&PrepareOptions { target })` | The prepare step of a two-phase commit, as `mascc prepare` does: validates the transaction as `txn.validate()` does and, if no finding blocks it, records it as prepared against the integration-branch commit it was validated against. It stays open (and keeps its write locks); a new write puts it back to active. Returns `PrepareResult { id, prepared, target, base, blocking, findings }`. |
| `txn.abort(&AbortOptions { reason, redo })` | Aborts the transaction, as `mascc abort` does: its write locks and its task's reservation are released (`redo: true` keeps the reservation), and the transactions that read its unlanded changes are warned. Returns `AbortResult { id, released, readers_warned }`. The next observation starts a new transaction. |
| `txn.lease()` | The lease of the workspace's open transaction: `Lease { state, expires_at, renewed_at }` (`state` is `Active`, `Expired` or `None`; `expires_at` in ms since the epoch; `renewed_at` the store revision of the last renewal), or `None` when none is open. Every call of the transaction renews it (at most once per tenth of the policy's `lease.ttl`, default 30 minutes). If none comes for that long, the lease expires (reason `lease_expired`): the transaction's write locks and task reservation are released, but it is not aborted: `txn.commit()` still lands it, and the next call makes it active again. A harness that polls `invalidations()` (or listens with `on_invalidate`) keeps its transactions alive. |
| `m.revision()` | The store's revision: a counter that every recorded event advances. mascc decides which of two events came first by their revisions, not by their times. |
| `m.close()` | Closes the database (dropping the `Mascc` does too). |
| `m.events(&EventsOptions::default().since(rev).kinds(["landed"]))` | The repository's event stream ([events.md](events.md)): an `EventStream`, an iterator of events in their JSON form (`serde_json::Value`), in revision order, replayed from `since`, then live; `next_timeout(d)`, `revision()` (where to resume), `close()`. Through a server, a gap or a lost connection is resumed by itself (the gap is given as `{"kind": "gap", "resumeFrom": …}`) unless `resume` is false. Without `since` it starts at the store's revision when it opens (`revision()` until the first event), and no event after that is lost, even to a connection dropped before the first one. |

A `Warning` is data: `kind`, `severity`, `path`, `symbol` and `facet` (for example `area` and `signature`) when mascc judged the change by symbols, `from: Source { agent, workspace }`, `text` (the sentence for the agent), `relevant`, `created_at`, and `as_of`: the store revision it was computed at (`Warnings` has `as_of` and `more` too). `commit()` returns the result (`Landed`, `Rejected`, `WouldLand`, `Deferred` or `Partial`), the reason, and the blocking findings. The observation types (`ReadObservation`, `WriteObservation`, `SearchObservation`) also take line ranges and git blob ids (`lines`, `old_lines`, `version_before`, `version_after`) if your harness already knows them. Every result type serializes (serde) to the JSON of the contract (spec/sdk.md): camelCase keys, the proto3 JSON names of mascc.v1 ([spec/grpc.md](../spec/grpc.md), "JSON names", lists where the shapes differ).

## What your harness decides

- **How to show warnings.** mascc does not talk to the agent. Put `m.format(warnings)` in the agent's next prompt or tool result, or build your own message from the fields.
- **Whether your agents read uncommitted changes.** A warning about a function the agent uses ends with "See their current code: `mascc diff --uncommitted src/geometry.py:area`". Through the SDK, call `txn.read("area", &ReadOptions::uncommitted())` and give the agent `text`: a read of their version, so code that uses it depends on their work. Or let the agent run `mascc diff --uncommitted` in its shell: a look, recorded as an event only (looking is not depending). A warning that shows the other agent's code (its `Now:`, `Returns:` or `Diff:` lines) counts as a read when `txn.invalidations()` delivers it, so code built from the warning alone is tracked too. A `deferred` commit that waits for the transaction it read from commits once that one has landed.
- **What to do when a landing is rejected.** For example: give the agent the findings and ask it to rebase and fix its work, start the task again in a new transaction (the same `task` keeps its landing priority), or abort it with `txn.abort(..)`. A `deferred` landing waits for other work: try again later.
- **When to bring main in.** With `automation.sync: auto`, `observe()` merges the integration branch into the workspace when something that landed concerns the work, as the hooks do after a tool call. Call `observe()` between your agent's steps, not while a tool of the agent is still writing files. With several hosts on one remote ([distributed coordination](../spec/distributed.md)), each `observe()` is in its host's log like a hook event, so the other hosts warn about it after their next `mascc sync`; keep the `Mascc` open while the agent works, since `close()` expires its work. Set `automation.sync: "advise"` and call `txn.sync()` yourself if you want to choose the moment.
- **When work is finished.** mascc does not decide when an agent is done. Call `commit(..)` when your agent's task is complete. (`automation.landing: on-done` is for the hooks, which see sessions end; through the SDK, you land.)
- **When an answer is lost, or two land.** A work lands once. `commit(..)` of work that landed already (its first answer was lost with its connection, another process landed it, or mascc landed it itself when the agent's turn ended under `automation.landing: on-turn`) is answered with that landing: `result` landed and `already_landed` (`alreadyLanded` in TypeScript): who landed it, when, and as which commit; nothing is done again. So the SDKs send a `commit` whose connection was lost once more by themselves, and if it is lost again, calling `commit()` again tells you whether it landed. While mascc's own landing of the work runs, `commit()` waits for it. If your harness commits the agent's work and lands it itself, set that owner's `automation.landing` to `manual` (spec/sdk.md "Landing work twice" says who lands when).
- **When a turn ends.** If some of your agents run without hooks (the Codex SDK, for example) and you pass their events to mascc with the TypeScript or Python SDK's `hook()`, end each of their turns with `endTurn(cwd, session)` (Python `end_turn`), whatever `automation.landing` says. Until a session's turn ends, it counts as working in its checkout, and the sync and the end-of-turn landing there wait for it if it works for another owner (or names none). A session of the same owner (`owner` in `begin` and `hook`) counts only while it is active: an event in the last 2 seconds, or a tool call in flight.
- **Where agents work.** A git worktree your harness creates itself needs nothing new: pass its path to `begin()`. To name it by its id instead (in a message to another process, for example), register it with `m.workspaces().register("git-worktree", path)` and pass the `Workspace` or its id to `begin()`. A clone your harness makes itself (`git clone <the shared remote>`) is registered with `m.workspaces().register("clone", dir)`; mascc then publishes its state after each `observe()` and before `commit()`, so other agents see its writes. Two agents in one checkout are two `begin()` calls with different `session` values; each is then warned about the other's writes to the same files, as in shared mode.

Identity and sessions belong to the harness. When you give `agent`, other agents' warnings use that name ("planner-3 (workspace …) changed the signature of …"). `task` connects the retries of one task. Without them, mascc uses a session per workspace, as the hooks do with the agent's session id. Give `session` if your harness has its own sessions.

## Policy

The policy can be an object instead of a file: `open(repo_dir, OpenOptions { policy: Some(serde_json::json!({ "warn": { "relevance": "lines" } })), ..Default::default() })`. It has the same shape as `.mascc/policy.json` (see [configuration.md](configuration.md)), whole or in part, is checked by the same rules when `open` runs, and overrides the policy files. With `policy_files: false`, only the object counts.

## Python

Install the [Python SDK](../sdk/python/README.md) from the repository with `pip install ./sdk/python` or `uv add ./sdk/python`. This installs `mascc` and its dependencies `grpcio`, `protobuf` and `googleapis-common-protos`.

For stig, install the [mascc binary](install.md) as well. The SDK connects to the [gRPC service](../spec/grpc.md) and starts `mascc serve` if needed. It finds the server's socket with `mascc store path --json`, calls `Open` (which checks the policy at once), and connects again by itself if the server restarts: transaction handles stay valid, so it needs no new `begin`. It has a synchronous API (`mascc.open(...)`) and an asyncio API (`await mascc.aio.open_async(...)`), the same types as dataclasses with snake_case names, and `MasccError` with the codes above plus the server's (spec/grpc.md "Errors"). Invalidations are pushed by the server (`m.on_invalidate(fn)`), not polled. Each session gets a server lease, kept alive while the `Mascc` is open and revoked by `close()`, as in the TypeScript SDK. Its example, [sdk/python/examples/two_agents.py](../sdk/python/examples/two_agents.py), is the example above in Python and prints the same output. See [sdk/python/README.md](../sdk/python/README.md) for the API, the rules for reconnecting, and where it differs from the Rust crate.

```python
import mascc

with mascc.open(repo) as m:
    reporter = m.begin(reporter_dir, agent="reporter", task="summary")
    reporter.observe(mascc.ReadObservation("src/geometry.py", content=GEOMETRY))
    print(m.format(reporter.invalidations()))
    rejected = reporter.commit()   # rejected.result == "rejected"; rejected.blocking: the findings
```

### The board in Python

`mascc.board`, in the same package, is the client of the board ([spec/board.md](../spec/board.md)): messages, threads, tasks with claims, inboxes, the board's event stream. Its tests run every call against the board service, `mascc board serve`. It is independent of stig: `from mascc import board` needs no repository, no state directory and no `mascc` program, and loads nothing of `mascc.open`'s code. It is asyncio: `board.connect("unix:<path>" or "<host>:<port>", token)`; items, schemas and tasks under `b.items`, `b.schemas`, `b.tasks`; idempotency keys by default, sent again with the same key when an answer is lost; the claim's fencing token attached to the claimant's writes; `b.tasks.run(task, fn)` claims, renews while `fn` runs and settles by its outcome; `b.events(cursor)` resumes from its last cursor when its connection drops (without a cursor: from `Open`'s cursor when it opens, so nothing after that is lost); errors are one exception per code of the spec, with its reason and next step (a lost connection, as when the server stops under a call, is `unavailable` reason `transport`, to retry, as in the TypeScript board client and the CLI). See [sdk/python/README.md](../sdk/python/README.md#the-board).

```python
from mascc import board

async def request_review(address):
    async with board.connect(address, profile="writer") as b:
        return await b.tasks.create("reports", "Review the report", "Check the totals against sales.csv")
```

## TypeScript

[sdk/typescript](../sdk/typescript/README.md) is the TypeScript package `mascc`, for Node 20 or later. It is a client of the gRPC service of `mascc serve` ([spec/grpc.md](../spec/grpc.md)): it has the same operations, as promises, and it finds the server of the repository or starts one (`mascc serve --exit-with <pid>`). For stig, install the [mascc binary](install.md). Run `npm ci` in `sdk/typescript` to build it first. From your application, run `npm install /path/to/mascc/sdk/typescript`. See the [package instructions](../sdk/typescript/README.md#install). Its two runtime dependencies are `@grpc/grpc-js` and `@bufbuild/protobuf` (pure JavaScript, no native code). It finds the server's socket with `mascc store path --json`, calls `Open` (which checks the policy at once), and connects again by itself if the server restarts: transaction handles stay valid, so it needs no new `begin`. `m.on('invalidate', fn)` is pushed by the server, not polled. Each session gets a server lease, kept alive while the `Mascc` is open and revoked by `close()`, as in the Python SDK; the two SDKs retry the same calls after a lost connection. `commit({ expect })` is a compare-and-swap. The README says how to install it, how it connects and reconnects, the whole API, and where it differs from the Python SDK and from the Rust SDK.

```ts
import { open } from 'mascc';

const m = await open(repo);
const reporter = await m.begin({ workspace: reporterDir, agent: 'reporter', task: 'summary' });
await reporter.observe({ kind: 'read', path: 'src/geometry.py', content: GEOMETRY });
console.log(m.format(await reporter.invalidations()));
const rejected = await reporter.commit();   // rejected.result === 'rejected'; rejected.blocking: the findings
await m.close();
```

### The board in TypeScript

The same package has a client of the board as a separate module, `mascc/board`. It uses nothing of the stig API above, and it does not need a git repository, a mascc state directory or the `mascc` program: only the address of a board service. `connect(address, token?)` takes `unix:<path>` (the socket of `mascc board serve`) or `<host>:<port>` over TLS. It has calls for messages and threads, tasks with claims, schemas, grants, the inbox, `events(cursor)` as an async iterator, and `wait(filter, cursor, timeout)`, which filter by channel, thread, type, labels, task state, author and kind. It makes the idempotency keys of writes itself, and it sends a claim's fencing token with the claimant's writes. `tasks.run(task, fn)` claims a task, keeps the claim alive while `fn` runs, and completes or fails the task by fn's outcome. Errors are typed exceptions (`ClaimLostError`, `ConflictError`, …) that carry the spec's reason and the next step to take. [sdk/typescript/README.md](../sdk/typescript/README.md#the-board-masccboard) has the whole API.

```ts
import { connect } from 'mascc/board';

async function requestReview(address: string) {
  const board = await connect(address, undefined, { profile: 'writer' });
  try {
    return await board.tasks.create('reports', {
      title: 'Review the report', text: 'Check the totals against sales.csv'
    });
  } finally {
    board.close();
  }
}
```

**Minting tokens.** A host system that holds a project's key (a web app that gives its people and agent runs access to the board) mints their tokens in process with `mascc/board`: the same tokens `mascc board token` mints, byte for byte ([spec/board.md §9.6](../spec/board.md#96-keys-and-tokens)), so `mascc board serve --listen` accepts them and tokens mascc mints verify in TypeScript. `SigningKey.load(path)` reads the key file `mascc board serve --key-init` makes (`SigningKey.generate(tenant, scope)` makes a new key, `save` writes it, and `addKey(keysFile, key.record())` gives it to the board); `key.mint({ principal, profile, caps, boards, ttl, ext })` mints, its capabilities the ones asked for intersected with the key's, and with `boards` (`['wb-7']`) for those boards of the project only (the board refuses it on any other, `forbidden` reason `board`); `key.narrow(token, { caps, boards, ttl })` mints a child that is never wider, never on more boards and never outlives its parent; `Keyring.load(keysFile).verify(token)` checks one as the board does. It needs nothing but `node:crypto` (Ed25519), under Node and Bun.

```ts
import { SigningKey } from 'mascc/board';

const key = SigningKey.load('/srv/board/signing-key.json');
const { token } = key.mint({ principal: 'ada', profile: 'fx', caps: 'dev/=read,post', ttl: 3600 });
const forRun = key.narrow(token, { caps: 'dev/parser/=read,post', ttl: 600 });
const forSandbox = key.mint({ principal: 'ada', profile: 'fx', boards: ['wb-7'], ttl: 600 }); // the board wb-7 only
```
