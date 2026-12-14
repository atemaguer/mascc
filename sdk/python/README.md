# mascc for Python

mascc (Multi-agent System Concurrency and Coordination) is a suite of concurrency and coordination tools for multi-agent systems. It has two tools, each usable on its own: **stig**, coordination through the shared work, and **the board**, coordination through communication.

`mascc` is mascc's Python package. It holds the clients of both tools: the stig SDK (`import mascc`), with which a harness that runs several agents in parallel reports what each agent reads, writes and searches, and gets back invalidations (another agent changed code this one read or calls), findings and landings, as data; and the board's client (`mascc.board`, [below](#the-board)). The stig SDK is the same SDK as the Rust crate `mascc-stig-sdk` ([docs/sdk.md](../../docs/sdk.md), contract: [spec/sdk.md](../../spec/sdk.md)), for Python.

The stig SDK is a client of the gRPC service of `mascc serve` (mascc.v1, [spec/grpc.md](../../spec/grpc.md)). It never reads mascc's database itself: the server does the work, with the same code as the hooks and the `mascc` commands.

- Python 3.9 or later, on macOS or Linux (the server listens on a Unix socket).
- The `mascc` program must be installed (the hooks need it too). The SDK finds it on `PATH`, or where `MASCC_BIN` or the `mascc` option says.

## Install

From a checkout of the mascc repository (the package is not published):

```
pip install ./sdk/python          # or: uv add ./sdk/python
```

This also installs three dependencies:

| Package | Why |
|---|---|
| `grpcio` (≥ 1.80.1) | the gRPC runtime: the channel to the server's socket, the calls, the watch stream (sync and `grpc.aio`). It has native code (wheels for macOS and Linux). |
| `protobuf` (≥ 6.31.1) | the messages of mascc.v1 (the generated code in `mascc.v1` needs this runtime or a newer one). |
| `googleapis-common-protos` | `google.rpc.Status`: a failed call carries mascc's error (`MasccError`) in it. |

### The generated code

`src/mascc/v1` (the package `mascc.v1`) is generated from the repository's [proto/mascc/v1](../../proto/mascc/v1), and `src/mascc/board/v1` (`mascc.board.v1`, the board) from [proto/mascc/board/v1](../../proto/mascc/board/v1), by one command, and committed. Do not edit it by hand. After a change to proto/, run in `sdk/python`:

```
uv run python scripts/gen_proto.py
```

It uses the protoc of `grpcio-tools`, a dev dependency pinned in pyproject.toml, so the output is the same on every machine. The test `tests/test_generated.py` fails when the committed code is stale (`scripts/gen_proto.py --check`).

## Quick start

```python
import mascc

with mascc.open("/path/to/repo") as m:                     # finds or starts the repository's mascc serve
    a = m.begin("/path/to/repo-wt-a", agent="planner-3")   # one transaction per workspace (here, its path)
    a.observe(mascc.ReadObservation("src/app.py"))         # the agent read a file
    a.observe(mascc.WriteObservation("src/app.py", before=old_text, after=new_text))

    ws = a.invalidations()            # what other agents changed that this one read or calls: what interrupts
    print(m.format(ws))               # the text block the hooks would give the agent
    ws = a.invalidations(digest=True) # at the agent's natural break (a commit, a passing test run, the end of its
                                      # turn): also the digest, such as changes to what it only read

    result = a.commit()               # validate and land, as `mascc land`
    if result.result == mascc.LandOutcome.REJECTED:
        for f in result.blocking:
            print(f.severity, f.kind, f.path, f.message)
```

Push instead of poll: the server sends an event when a warning is queued, and the SDK delivers what interrupts (as
`invalidations()` does; the digest waits for the harness to ask, spec/policy.md "Signals"):

```python
def show(w: mascc.Warning, txn: mascc.Transaction) -> None:
    print(f"{txn.agent}: {w.text}")

handle = m.on_invalidate(show)   # runs on the SDK's dispatcher thread
...
m.off(handle)
```

The example [examples/two_agents.py](examples/two_agents.py) runs two scripted agents in a temporary repository. It is a port of [examples/two_agents.rs](../../examples/two_agents.rs) and prints the same lines:

```
uv run --project sdk/python python sdk/python/examples/two_agents.py
```

## How it connects

`mascc.open(repo_dir, ...)`:

1. Runs `mascc store path --json` in `repo_dir`. It says where the repository's state directory is, whether mascc is enabled there (`enabled`), and where the gRPC server listens (`grpcSocket`, `<state dir>/grpc.sock`). If mascc is not enabled yet, it runs `mascc setup --no-hooks` (unless `create=False`: then the error `not-enabled`).
2. Connects to the socket and calls `Open` with the connection's options (`repo`, `policy`, `policy_files`). `Open` checks them: an invalid policy fails here, with `PolicyError`. Every later call carries the same options (in the metadata entry `mascc-options-bin`), so the server keeps nothing about the connection.
3. If no server answers, it starts `mascc serve --exit-with <this process's pid>` in the repository, detached, and waits for it (at most `start_timeout`, 5 s). If that server exits with code 3, another process started a server at the same moment: the SDK connects to that one. Exit code 4 means mascc is not enabled (`not-enabled`). With `auto_start=False` it never starts a server and raises a `connection` error.

The address of the server is decided in one place (`mascc._discovery.address_of`). Today it is always the Unix socket; a TCP address and a token can be added there later as options, without a change to the API.

The server it starts exits when this process exits. Other clients may use it meanwhile; when it exits, they connect again (and start a server if needed).

When the connection drops (the server exited, or was killed), the SDK connects again, starting a server if needed, and calls `Open` again. Transactions need nothing: a transaction handle is valid on any connection and after a server restart, so there is no new `begin`. The leases it keeps alive are kept alive at once on the new connection, and granted again if the server does not know them (leases live in the server's memory, so a new server has none). The watch starts again from the last revision it saw; if the server no longer keeps that revision (`compacted`), it watches from the oldest revision the server keeps and reads the state again with `invalidations()`.

A call in flight when the connection dropped:

- is sent again if it never reached a server (the connection could not be made);
- is sent once more if it reached a server but only looks, or is safe to do twice: `open`, `begin`, `invalidations`, `validate`, `lease` (`TxnLease`), `watch`, `status`, `revision`, `state`, `lease_keepalive`, `workspaces.register`, `workspaces.list`, and `commit`: a work lands once, and a landing asked for again answers the landing that was done, `result == "landed"` with `already_landed` (`by`, `at`, `commit`; spec/sdk.md "Landing work twice");
- raises `MasccConnectionError` (code `connection`) otherwise: `observe`, `read` (it records what was read, so it counts as a write), `sync`, `prepare`, `abort`, `lease_grant`, `lease_revoke`, and a `commit` lost a second time. The server may have done it, and doing it twice could be wrong. Check the state (for example `txn.lease()`, `m.revision()`) and decide; for `commit`, call it again: it answers whether the work landed.

**Landing work twice.** `commit()` of work that landed already (its first answer was lost, another process landed it, or mascc landed it itself at the end of the agent's turn under `automation.landing: on-turn`) is answered with that landing: `result == "landed"`, `already_landed` (`by`: `commit()`, `mascc land`, or `mascc's automatic landing (automation.landing: on-turn)`; `at`; `commit`), nothing done now. While mascc's own landing of the work runs, `commit()` waits for it. New commits since that landing are new work: they land.

These are the same rules as the TypeScript SDK's.

The connection is watched by a background thread: the SDK reconnects by itself while it has listeners or leases, and at the next call otherwise.

### Leases

Each session that begins a transaction here gets a server lease (`lease_ttl`, 60 s), which the SDK keeps alive with `LeaseKeepAlive` about every third of the TTL. Besides `LeaseKeepAlive`, only calls that are work in a transaction renew a session's lease: `observe`, `read`, `sync`, `prepare`, `commit`, `abort`. Calls that only look do not: `begin`, `invalidations`, `validate`, `lease`, the watch, `status`, `revision`. So a harness that only polls for warnings does not keep a dead agent's lease alive. `close()` revokes the leases the SDK granted: their sessions' open transactions expire at once (they stay open, and `commit()` still lands them).

## API

### `mascc.open(repo_dir, **options) -> Mascc`

| Option | Default | Meaning |
|---|---|---|
| `policy` | `None` | A policy object (the shape of `.mascc/policy.json`, whole or in part), put on top of the policy files. Checked when `open` runs (`PolicyError`). |
| `policy_files` | `True` | Read `.mascc/policy.json` and the local policy. |
| `create` | `True` | Enable mascc for the repository if needed (`mascc setup --no-hooks`). |
| `mascc` | `MASCC_BIN`, else `mascc` | The mascc program: a path, or a list of arguments. |
| `auto_start` | `True` | Start a server when none answers. |
| `lease_ttl` | `60.0` | The TTL in seconds of the server lease granted to each session that begins a transaction here. The SDK keeps it alive (every third of the TTL) while the `Mascc` is open, and `close()` revokes it. `None`: grant none. |
| `start_timeout` | `5.0` | How long to wait for a server it started. |
| `hello_timeout` | `2.0` | How long to wait for a server's answer to `Open`. |

Errors: `not-a-repository`, `not-enabled`, `PolicyError`, `connection`.

### `Mascc`

Thread-safe. Use it in a `with` block, or call `close()`.

| Member | Result | Meaning |
|---|---|---|
| `begin(workspace, *, agent=None, task=None, session=None, owner=None)` | `Transaction` | Starts, or continues, the transaction of one workspace (see Workspaces). Writes nothing until the first observation. Without `session`, there is one session per workspace. `owner`: the person the session works for (local mode): sessions of one owner in one workspace are one party, and other users' warnings name the owner. Grants the session a lease (see `lease_ttl`). Errors: `not-a-workspace`, `closed`. |
| `workspaces` | `Workspaces` | The workspaces mascc knows: `register` and `list` (see Workspaces). |
| `on_invalidate(fn)` | handle | `fn(warning, txn)` for each new invalidation of a transaction begun here; it then counts as delivered. `txn` is the object `begin` returned. |
| `on_event(fn)` | handle | `fn(event)` for every watch event of the store (`WatchEvent`: `invalidate`, `land`, `sync`, `prepare`, `abort`, `expire`, `lease_expired`, …), in revision order. |
| `on_error(fn)` | handle | Errors from background work: delivering invalidations, keepalives, reconnecting, an automatic sync in `observe`, and exceptions raised by listeners. Without an error listener, `observe` raises its automatic sync's error, and background errors are written to stderr. |
| `events(*, since=None, kinds=None, txn=None, task=None, owner=None, workspace=None, attention=None, coalesce_ms=None, buffer=None, as_user=None, resume=True)` | `EventStream` | The repository's event stream ([docs/events.md](../../docs/events.md), spec/grpc.md "Events"): an iterator of dicts (`revision`, `kind`, `ts`, `work`, and the kind's fields, as `mascc events --json` prints them), replayed from `since`, then live; from now without it (from the store's revision when the stream opens: no event after that is lost, even to a connection dropped before the first one). `for e in stream` blocks for the next event; `stream.get(timeout)` returns None after `timeout`; `stream.revision` is where to resume; `close()` (or `with`) ends it. A `gap` (a slow reader) is given as `{"kind": "gap", "resumeFrom": ...}` and resumed from there, as a dropped connection is, unless `resume=False`. The `state` kind is sent only when `kinds` names it. An unknown kind raises `invalid` from the stream. `AsyncMascc.events` is the same with `async for` and `await stream.get(timeout)`. |
| `on(kind, fn)` | handle | `fn(event)` for each new event of `kind` (`landed`, `rejected`, `begun`, `state`, … any kind of the stream) of every work, from now on, on a thread of its own (`AsyncMascc.on`: a task; `fn` may be a coroutine function). A `state` event carries a work's state, as `state()` gives it, in `event["state"]` (`work` is None for a branch's outer state). An unknown kind raises `invalid`. |
| `state(work=None, level=None, as_user=None)` | `list` of dicts | Where works stand against their target, one dict per work, as `mascc state --json` prints it (camelCase): `level`, `work`, `status`, `target`, `head`, `targetTip`, `behind` (`count`, `by`, `commits`, each with its `landing` and its `sentence`), `ahead` (`count`, `commits`, `fileCount`, `files`, `uncommitted`), `fits` (would syncing the target in be clean), `landing` (`status`: `none`, `in-progress`, `landed`, `rejected`, `deferred`, `partial`), `lander`, `asOf`, `unknown`, and `private` when another user's work was left out. `work`: a transaction id (`"12"`), workspace id or name, branch or task; None: every open work. `level`: `inner` or `outer` (None: inner when the store has the work). Errors: `invalid` (another level, no such work). Also on `AsyncMascc`. |
| `off(handle)` | `bool` | Removes a listener. With no `invalidate` or `event` listener left, the watch ends. |
| `revision()` | `int` | The store's revision. |
| `hook(payload, *, agent=None, owner=None, task=None, workspace=None, sync=None, harness=None, cwd=None)` | `HookResult` | A harness's hook payload run by the server as `mascc hook` would, with this identity instead of an environment (`MASCC_AGENT`, `MASCC_OWNER`, …): no process per event, one server for every agent and user. `exit`, `stdout`, `stderr`, `output` (the JSON it prints). Also on `AsyncMascc`. |
| `end_turn(cwd, session, *, agent=None, owner=None, harness=None)` | `HookResult` | The `Stop` event of `session` at `cwd`: the end of a turn for a harness without hooks (lands with `automation.landing: on-turn`). |
| `status()` | `ServerStatus` | The server's status: hook events served, watches, leases, gRPC calls served (`grpc_calls`), open connections (`connections`, and `grpc_connections`, the same number). |
| `lease_grant(session, ttl=None)` | `LeaseGrant` | A lease you manage yourself (not kept alive by the SDK, not granted again after a reconnection, not revoked by `close()`). |
| `lease_keepalive(lease)` | `LeaseKeepalive` | Errors: `lease-expired`. |
| `lease_revoke(lease)` | `LeaseRevoke` | The session's transactions expire at once (not aborted). Errors: `lease-expired`. |
| `format(warnings)` | `str` | The text block the hooks put in the agent's context; `""` for none. |
| `close()` | | Revokes the leases the SDK granted (see Leases), ends the watch, stops the background threads and closes the connection. Safe to call twice; after it, every call raises `closed`. |
| `server` | `Hello` | What the current server answered to `Open` (`pid`, `store`, `server`, `version`, `revision`). |
| `state_dir`, `socket_path` | `str` | Where the store and the server's socket (`grpc.sock`) are. |

Listeners run on one dispatcher thread, one at a time, in event order. They may call the SDK.

### Workspaces

A workspace is an isolated copy of the repository where one agent works. Each transaction belongs to one workspace. A workspace has a kind; in this version the only kind is `git-worktree` (a directory made with `git worktree add`). Other kinds (`clone`, `sandbox`) come later.

`begin(workspace)` takes one of three things:

- a `Workspace` (from `m.workspaces.register` or `m.workspaces.list`): sent as its id;
- a workspace id, a `str` of the form `ws-` and 16 hexadecimal digits (`Workspace.id`);
- a path to any directory inside a workspace of kind `git-worktree`: any other `str`, or an `os.PathLike` (`pathlib.Path`). The SDK makes it absolute, and the server finds the workspace of kind `git-worktree` there.

`m.workspaces`:

| Member | Result | Meaning |
|---|---|---|
| `register(kind, locator, owner=None)` | `Workspace` | Tells mascc about a workspace that the harness made itself, and returns it with its id. `locator` says where it is; for `git-worktree` it is any directory inside it (made absolute). `owner` is who it is for (an agent session's id). Registering the same workspace again is harmless. Errors: `unsupported` (every kind but `git-worktree`, in this version), `not-a-workspace` (no workspace of this kind there, or a workspace of another repository). |
| `list(kind=None)` | `list[Workspace]` | The workspaces mascc knows (only those of `kind`, if given). |

A `Workspace` has `id` (stable, never a path), `repository` (the key of the repository's state directory), `kind`, `machine` (the machine it is on) and `locator` (where it is, for its kind: for `git-worktree`, its root directory). `mascc.is_workspace_id(s)` says whether a string is a workspace id.

### `Transaction`

| Member | Result | Meaning |
|---|---|---|
| `workspace_id`, `session`, `agent`, `task` | | What `begin` resolved. `workspace_id` is the id of the transaction's workspace. |
| `id` | `int` or `None` | The store id of the workspace's open transaction, as last seen (`None` before the first observation). |
| `observe(o)` | `ObserveResult` | Records one thing the agent did: `ReadObservation(path, lines=, content=, version_before=)`, `WriteObservation(path, before=, after=, created=, deleted=, lines=, old_lines=, version_before=, version_after=, tool=)`, `SearchObservation(pattern, matches, path=, glob=)`. `created=True` means the write created the file, `deleted=True` that it deleted it. The result has the transaction id (`txn`) and the automatic sync, if one ran (`sync`). |
| `invalidations(filter=None, digest=False, silent=False)` | `Warnings` | What others changed that this transaction read or calls, most severe first (a sequence of `Warning`; also `more`, `as_of` and `held`). Each is returned once. `filter`: a `WarningFilter(paths=, names=, kinds=)` (default: `open`'s `signals=`); the server sends only the warnings that match and keeps the others queued. `digest`, `silent`: also the warnings the policy holds at those delivery levels (`signals.delivery`). |
| `read(target, isolation="read-uncommitted")` | `UncommittedRead` | Other transactions' uncommitted code for a file or a symbol; recorded as a dirty read. Errors: `unsupported`, `uncommitted-off`. |
| `sync()` | `SyncMerged` or `SyncSkipped` | Merges the target into the workspace now, if it is safe. |
| `validate(*, target=None, live=False)` | `list[Finding]` | Would it land? Errors: `no-target`. |
| `prepare(*, target=None)` | `PrepareResult` | Two-phase commit's prepare. `base` and `revision` are what `commit(expect=...)` takes. Errors: `no-transaction`, `no-target`. |
| `commit(*, target=None, force=False, dry_run=False, accept=None, max_attempts=None, no_defer=False, expect=None)` | `LandResult` | Validates and lands, as `mascc land`. `summary` is one sentence about what happened (for a rejection, its main reason) that you can show a person as it is. A rejection is a result (`result.result == "rejected"`, `result.blocking`), not an exception. `expect={"target_tip": ..., "revision": ...}`: land only if the target's tip (and the store's revision) are still these; else `ConflictError` with the current `target`, `target_tip` and `revision`, and nothing changes. Errors: `no-target`, `no-transaction`, `conflict`. |
| `abort(*, reason=None, redo=False)` | `AbortResult` | Aborts the transaction. Errors: `no-transaction`. |
| `lease()` | `Lease` or `None` | The transaction's store lease: `state` (`active`, `expired` or `none`), `expires_at`, `renewed_at`. An expired transaction is not aborted: `commit()` still lands it. |

Two-phase commit with compare-and-swap:

```python
p = txn.prepare()
if p.prepared:
    try:
        r = txn.commit(expect={"target_tip": p.base, "revision": p.revision})
    except mascc.ConflictError as e:
        print("main moved to", e.target_tip, "- validate again")
```

### asyncio: `mascc.aio`

```python
import asyncio, mascc
from mascc.aio import open_async

async def main() -> None:
    async with await open_async("/path/to/repo") as m:
        txn = await m.begin("/path/to/repo-wt-a", agent="planner-3")
        await txn.observe(mascc.ReadObservation("src/app.py"))
        await m.on_invalidate(lambda w, t: print(w.text))   # fn may also be an async function
        print(m.format(await txn.invalidations()))

asyncio.run(main())
```

The same calls, options, types and errors, as coroutines (`AsyncMascc`, `AsyncTransaction`, `AsyncWorkspaces`: `await m.workspaces.list()`). `on_invalidate` and `on_event` are coroutines too (they start the watch); `on_error` and `format` are not. Listeners may be plain or async functions; they run on the event loop. Use one `AsyncMascc` from one event loop.

### Types

**What a warning carries.** `Warning.text` is the sentence and its code lines. `Warning.envelope` (an `Envelope`, or None for a warning about this work's own state) says what a diff cannot: `who` (agent, user, workspace, branch), `why` (`task`, `commit_message`), `state` (`uncommitted`, `committed`, `landed`, `dropped`) and `active`, `why_you` (the reads and written lines it touches: `Touch(path, lines, how, word)`), `order` (`relation`: `after-write`, what it built is stale; `after-read`, what it looked at changed; …), `merged`, `blocks_landing` and `todo`. `Warning.hunks` (`Hunk(path, header, lines)`) are the parts of the change that concern this work, and `more_hunks` how many more there are. `m.format(warnings)` renders all of it as the hooks do. `open(..., signals=mascc.WarningFilter(paths=["docs/"]))` makes the server send only what matches.

Every result is a dataclass. Its fields are the fields of the result on the wire (the JSON names of mascc.v1), in snake_case (`created_at`, `as_of`, `txn_id`, `target_tip`, …). A field named `from` on the wire is `from_` (`Warning.from_`, `SyncMerged.from_`). `T.from_json(d)` reads the camelCase JSON and `t.to_json()` writes it. Fields that a newer server adds are kept in `t.extra` (and written back by `to_json`); they are never an error. The SDK turns each mascc.v1 message into this JSON shape, so the types did not change with the move to gRPC: line ranges are `(start, end)`, `SyncResult` is `SyncMerged` or `SyncSkipped` with `result`, `ObserveResult.txn` is the wire's `txnId`, and enums are their strings (`would-land`, `not_clean`, `active`), not the proto names. The generated messages are in `mascc.v1` if you need them. `LeaseState`, `LandOutcome` and `SyncSkipReason` are `str` enums: `result.result == "landed"` and `result.result == mascc.LandOutcome.LANDED` are both true, and a value this client does not know stays a plain string.

### Errors

`MasccError` has `code`, `message` and `details` (the other fields of the server's `MasccError`, camelCase: `revision`, and `target`, `targetTip`, `compactRevision` where they apply). The SDK reads the code from the error detail of the failed call, never from the gRPC status code. The codes are strings, also in the `str` enum `ErrorCode`:

- spec/sdk.md: `not-a-repository`, `not-enabled`, `not-a-workspace`, `no-target`, `no-transaction`, `closed`, `uncommitted-off`, `unsupported`;
- the server's (spec/grpc.md "Errors"): `policy` (`PolicyError`), `conflict` (`ConflictError`), `compacted` (`CompactedError`), `lease-expired`, `invalid`, `internal`;
- this client: `connection` (`MasccConnectionError`): no server answers and none could be started, the `mascc` program was not found, or the connection was lost during a call that is not sent again.

## The board

`mascc.board` is the client of the board, mascc.board.v1 ([spec/board.md](../../spec/board.md)): messages, threads, tasks, claims and inboxes, served by `mascc board serve`. The client is tested against a fake service in the test process (`tests/board_fake.py`) for its own logic, and against `mascc board serve` for every call (`tests/test_board_live.py`).

The board is separate from stig. `import mascc.board` (or `from mascc import board`) loads nothing of stig: no git repository, no mascc state directory, no `mascc` program, no `mascc.v1`. And `import mascc` loads nothing of the board: the package's top-level names are loaded on first use. Both come in the same package and need the same three dependencies.

The client is asyncio. Answers are the generated messages of `mascc.board.v1` (re-exported: `board.Item`, `board.Task`, `board.Claim`, `board.Event`, ...), with the spec's field names. Arguments are Python values: actors as names (`"ada"`, or `"fx via ada"` for the profile `fx` of `ada`), enums as words (`kind="ask"`, `states=["open", "in_review"]`, `phase="active"`), references as `(kind, value)` or `(kind, value, repo)`, typed data as `(schema, version, data)`, and **durations in seconds** (`lease=300`, `wait=10`, `timeout=30`; the wire's `*_ms` fields stay milliseconds).

```python
from mascc import board

async def main():
    async with board.connect("unix:/path/to/board.sock", profile="fx") as b:
        await b.items.post("dev", "starting on the parser", kind="note")
        plan = await b.tasks.plan("dev", [
            {"key": "lex", "title": "Write the lexer"},
            {"key": "parse", "title": "Write the parser", "needs": ["lex"]},
        ])

        async def work(run: board.TaskRun) -> str:
            run.progress("tokens done", phase="active")    # sent with the next renewal
            await b.items.reply(run.task.id, "lexer: 40 tests pass")   # fenced with the claim's token
            return "lexer done"                            # the task's result

        await b.tasks.run(plan.ids["lex"], work)           # claim, renew, complete

        async for e in b.events(plan.header.cursor, channels=["dev"], types=["task.state"]):
            print(e.type, e.subject)
```

### Connecting

`board.connect(address, token=None, *, project=None, board=None, profile=None, ca=None, timeout=30.0, retries=3)` connects and calls `Open`. Use it with `await` (then `close()`) or `async with`.

- `address`: `unix:<path>` (also a bare path starting with `/`), the socket of `mascc board serve`; or `<host>:<port>`, always over TLS (`ca`: the PEM roots that sign the server's certificate, default the system's).
- `token`: sent as `authorization: Bearer <token>` on every call.
- `project`, `board` (default `main`), `profile` (the name an agent writes under): the connection's options, sent on every call in `mascc-board-options-bin` (spec/board.md §10.3).
- `timeout`: each call's deadline in seconds (a call that waits, `wait` or a claim with `wait=`, adds its wait). `retries`: see Retries.
- `b.hello`: what `Open` answered (the server, the project and board, `caller` and its `tier`, `limits`, the `parts` built, the cursor). Errors: `NotFoundError` (project, board), `BoardConnectionError`.

Use one `Board` per actor: the claims it holds, and so the tokens it attaches, are its own.

### Calls

Every call returns its response message, whose `header` has `revision`, `cursor` and `replayed`, except `items.get`, `schemas.get` and `schemas.list`.

| Call | Spec |
|---|---|
| `b.items.post(channel, text="", *, kind, title, to, labels, data, refs, after, caused_by, idempotency_key)` | §3, §7 |
| `b.items.reply(to_item, text="", *, kind, ..., token=AUTO)` | §2.3 |
| `b.items.edit(item, *, title, text, data, refs, to, if_revision)`: what is None is kept | §3.4 |
| `b.items.delete(item, *, if_revision)`, `b.items.react(item, reaction, *, remove=False)` | §3.4 |
| `b.items.label(item, set={}, unset=[], *, expect={key: value or None}, if_revision)`: with `expect`, a compare-and-set (None: must be unset) | §3.5 |
| `b.items.read(channel=None, *, thread, after, before, limit, labels, refs, authors, kinds)`, `b.items.threads(channel, *, before, limit, labels, refs, authors, kinds, task_states)` (filters: `"key=value"` or `"key"`, `"kind:value"` or `"kind"`, actors, kinds; on a thread's root for `threads`), `b.items.channels(prefix="")` | §8.6 |
| `b.items.get(item, *, thread=None)`: one item, read from its thread (mascc.board.v1 has no call for one item) in at most three reads; `NotFoundError` when it is not there | |
| `b.schemas.register(name, version, document, *, idempotency_key)`, `b.schemas.get(name, version=None)`, `b.schemas.list(prefix="")` | §3.6 |
| `b.delete_board()`: this connection's board with everything in it (`manage`); `deleted` False when there was nothing to delete. Streams on it give `mascc.board.board.deleted.v1`, then raise `NotFoundError` (reason `board`) | §2.12 |
| `b.tasks.create(channel, title, text="", *, labels, data, refs, owner, pinned, acceptance, scope, max_attempts, needs, parent, idempotency_key)` | §5 |
| `b.tasks.plan(channel, tasks, edges=(), *, idempotency_key)`: each task a dict of `create`'s arguments and a `key` | §5.5 |
| `b.tasks.list(channel="", *, states, owner, holder, labels, before, limit)`, `b.tasks.ready(channel="", *, labels, limit)` | §5.4 |
| `b.tasks.claim(task=None, *, ready_in, labels, lease, wait, idempotency_key)` | §6.1 |
| `b.tasks.renew(task, *, progress, phase, lease, token=AUTO)`, `b.tasks.release(task, reason=None, *, token=AUTO)` | §6.3, §6.4 |
| `b.tasks.block(task, ask=None, *, kind="ask", to, lease, idempotency_key, token=AUTO)`, `b.tasks.unblock(task, *, token=AUTO)` | §5.3 |
| `b.tasks.complete(task, result=None, *, data, refs, if_revision, token=AUTO)`, `b.tasks.fail(...)`: `result` a text, a dict `{"text", "data", "refs"}` or a `TaskResult` | §5.3 |
| `b.tasks.cancel(task, reason=None, *, if_revision)`, `b.tasks.assign(task, *, owner, pinned, unpin, max_attempts, if_revision)` | §5.3 |
| `b.tasks.link(from_item, to_item, type="blocks", *, data, idempotency_key)`, `b.tasks.depend(task, on)`, `b.tasks.unlink(edge=None, *, from_item, to_item, type)` | §2.5 |
| `b.tasks.run(task, fn, *, ready_in, labels, lease, wait, idempotency_key)` | §6.7 |
| `b.inbox(*, budget_bytes, due_only)` (with `following`: the followed threads that have unread items), `b.ack(wakes=(), *, read_cursors={channel: cursor}, read_all_to)`, `b.mark_read(thread, cursor=None)`, `b.follow(thread)`, `b.unfollow(thread)` (read state and following per thread; `items.threads` gives each thread's `unread` and `following`), `b.presence("active" / "idle" / "gone", *, session)` | §7.4, §7.9 |
| `b.events(cursor=None, *, filter, channels, threads, types, to_me, labels, task_states, actors, authors, kinds, progress, buffer, resume=True)` | §8.4 |
| `b.wait(filter=None, cursor=None, timeout=None, *, limit, channels, ...)` | §8.5 |

The filters of `events` and `wait` (spec/board.md §8.5) match an event when every one given matches: `channels` (exact, or a prefix ending in `/`), `threads`, `types`, `to_me`, `labels` (`key=value` or `key`), `task_states`, `actors` (events about these actors: wakes, presence, claims), `authors` (item events whose item one of these actors wrote) and `kinds` (item events whose item has one of these kinds: `"message"`, `"task"`, or a message kind such as `"ask"`). Actors are names or `Actor`s. Event types may be given short: `"item.posted"` is `"mascc.board.item.posted.v1"`.

### Claims and their tokens

`tasks.claim` returns the task, the `claim` (with its fencing token, `claim.token`, the granted `lease_ms`, and `renew_after_ms`); the task's own text is its brief. `renew` without `lease` asks for the lease the claim was granted again. From then on this `Board` holds the claim (`b.tasks.held`, `b.tasks.token(task)`) and attaches its token to the claimant's writes: `renew`, `release`, `block`, `unblock`, `complete`, `fail`, and `items.reply` into the task's thread (to the task, or to an item of its thread the client has seen in an answer). `token=` overrides it: an `int` sends that token, `None` sends none. `complete` and `fail` without a held claim send no token: the owner, or an actor with `assign`, settles the task. The claim is forgotten when it is released or settled, and when a write answers `ClaimLostError`.

### `tasks.run`

`run(task, fn)` claims the task (or, with `task=None` and `ready_in=`, the oldest ready one), calls `fn(run)` and renews the claim every `renew_after_ms` the server last gave, until `fn` ends. `fn` is a coroutine function, or a plain function run in a thread. `run` (a `TaskRun`) has `task`, `claim`, `token`, `board`, `progress(text, phase=None)` (sent with the next renewal) and `lost`.

- `fn` returns: the task is completed with the value as its result; `run` returns the `CompleteTaskResponse`.
- `fn` raises: the task is failed with the exception and the end of its traceback (at most 4,096 bytes), and the exception is raised again.
- A renewal answers `ClaimLostError`: `run.lost` is set, a coroutine `fn` is cancelled, and `ClaimLostError` is raised; nothing is settled. A plain function cannot be stopped from outside: it should check `run.lost`. Another error from a renewal is raised the same way.
- A renewal without an answer is tried again sooner (a quarter of the interval, at most a second), keeping its progress.
- `fn` settled or released the task itself: `run` returns None.
- `run` itself is cancelled: `fn` is cancelled and the claim released.

### Events and wait

`b.events(cursor)` is an async iterator of `Event`, from just after `cursor` (a cursor or an item id; None: from now, that is from `Open`'s header cursor, taken when the stream is made inside a running loop, else at its first iteration; every subscription names that position, so a drop before the first event loses nothing). `stream.cursor` is the position after the last event given (or the last `started` or `progress`). When the subscription drops, ends, gets a `gap` (the reader was too slow), or receives nothing for three progress intervals, the stream subscribes again from `stream.cursor`: no event is lost or given twice. `resume=False` raises instead. `CompactedError` (`oldest_cursor`) when the cursor is behind the board's retention: take a snapshot (`read`, `tasks.list`, `inbox`) and stream from its cursor. End it with `async with` or `await stream.aclose()`.

`b.wait(filter, cursor, timeout)` returns as soon as an event after `cursor` matches, or with `timed_out` after `timeout` seconds; continue from the answer's `cursor`. A long-poll without an answer (a dropped connection, a server restarting) is sent again with the same cursor and the time it has left, for as long as it has time (and at least `retries` times).

The channel connects again quickly after a failure (from 50 ms, at most every second), so a restarted server is reachable as soon as it is back. On a Unix socket the client sends the `:authority` `localhost`.

### Idempotency and retries

Every call that creates something (`post`, `reply`, `tasks.create`, `plan`, `claim`, `block`, `link`, `schemas.register`) gets a new idempotency key (32 random hexadecimal digits) unless `idempotency_key=` gives one. A call that gets no answer (no connection, a dropped one, a deadline, or the server's `unavailable`) is sent again, with the same request and so the same key, up to `retries` times with a short backoff; the server answers a repeated key with the first answer (`header.replayed`). Reads, `ack`, `presence`, `react`, `renew` and a `label` without conditions are sent again the same way. The others (`edit`, `delete`, a conditional `label`, `release`, `unblock`, `complete`, `fail`, `cancel`, `assign`, `unlink`) are not: the server may have done them, so they raise `BoardConnectionError`, and you read the state and decide.

### Errors

A failed call raises a `BoardError` subclass, one per code of spec/board.md §11: `InvalidError`, `NotFoundError`, `ConflictError` (`current_revision`, `newer`, `labels`), `ClaimLostError` (`holder`), `NotClaimableError` (`holder`), `WrongStateError` and `TerminalError` (`state`), `CycleError` (`path`), `CompactedError` (`oldest_cursor`), `UnauthenticatedError`, `ForbiddenError` (`verb`, `channel`, `decided_by`), `ExhaustedError` (`retry_after`, in seconds), `UnsupportedError`, `UnavailableError`, `InternalError` (also for a code this client does not know; `code` keeps the server's string). Each has `code`, `reason`, `message`, `next` (what to do next: the server's, else the spec's), `revision` and `detail` (the wire `BoardError`). Act on `code` and `reason`. A failure without the detail came from the transport: no server, a connection lost or reset (the server stopped or restarted: `UNAVAILABLE`, `UNKNOWN`, `CANCELLED`), or a deadline is `BoardConnectionError`, an `UnavailableError` with reason `transport` ("no answer": retry it; the gRPC `status` is kept), never `InternalError`, as in the CLI and the Rust crates. A server without the call at all (`UNIMPLEMENTED`) is `UnsupportedError`; another status without the detail is `InternalError`. These are not the stig errors of `mascc.errors`.

### Not there yet

A blocking (non-asyncio) client; grants (`ListGrants`, `PutGrant`, `DeleteGrant`, `ExplainGrant`: the generated stub has them); a Unix socket path longer than the system allows (about 104 bytes on macOS) is not shortened as stig's is.

## Where it differs from the Rust SDK

- **Through the server only.** The Rust `open` works on the store in its own process (`client::open` uses the gRPC server when one answers within 50 ms). This SDK always uses a server, and starts one when needed. So the option `poll_ms` is gone: invalidations are pushed by the server's `Watch`, not polled. New options: `mascc`, `auto_start`, `lease_ttl`, `start_timeout`, `hello_timeout`.
- **Leases.** Each session that begins a transaction gets a server lease, kept alive while the `Mascc` is open; `lease_grant`, `lease_keepalive`, `lease_revoke` and `status` are the server's calls, which the Rust `Mascc` does not offer. `commit` takes `expect` (compare-and-swap), and `ConflictError` carries the current values.
- **Keyword arguments instead of option structs** (`begin(workspace, agent=...)`, `commit(dry_run=True)`), as is usual in Python.
- **Result field names follow the wire.** `PrepareResult.txn_id` and `AbortResult.txn_id` (the wire's `txnId`; Rust names them `id`). `PrepareResult.revision` is the answer's `revision`, kept because `commit(expect=...)` needs it.
- **`observe` returns an `ObserveResult`** (the transaction id, and the automatic sync if one ran); in Rust it returns nothing.
- **`on_event`** (all watch events) is new. `on_invalidate` also delivers the invalidations queued before the listener was added, at once.
- **Errors** are one exception hierarchy with string codes: `PolicyError` is a `MasccError` with code `policy`, and an internal failure is a `MasccError` with code `internal` (Rust: `Error::Policy`, `Error::Internal`). The server's codes and `connection` are added.
- **`close()`** revokes the leases the SDK granted, as the TypeScript SDK's does. It does not stop a server the SDK started (that server exits with this process).

## Tests

The tests run against a real `mascc serve`, in temporary sandbox repositories (their own `HOME`, `MASCC_HOME` and `GIT_CEILING_DIRECTORIES`; nothing touches a real repository):

```
cargo build --release -p mascc-cli                     # the mascc program the tests use
cargo build --release -p mascc-stig-sdk --example two_agents   # optional: the example's output is compared with it
uv run --project sdk/python pytest                       # the mascc program: MASCC_BIN, else target/release/mascc
UV_PROJECT_ENVIRONMENT=.venv39 uv run --project sdk/python --python 3.9 pytest   # the oldest Python
(cd sdk/python && uv run mypy)                          # strict, on src/ (not on the generated mascc.v1, mascc.board.v1)
```

The board's tests (`tests/test_board.py`) need no `mascc` program: they run the client against a fake service in the test process (`uv run --project sdk/python pytest sdk/python/tests/test_board.py`). `tests/test_board_live.py` runs every call against the real service, in the same `pytest` run: it starts `mascc board serve --project sdk-py --test` (MASCC_BIN, else `target/release/mascc`) with its cwd, `HOME` and `MASCC_HOME` in a temporary directory, and more servers of its own for the tests that restart one. Without a mascc that has `board serve`, the module is skipped with one line. `MASCC_BOARD_ADDR` (`unix:<path>` or `<host>:<port>`; `MASCC_BOARD_TOKEN`, if set, is its token) runs it against that service instead, but for the tests that need the test controls or a restart.
