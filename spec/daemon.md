# The daemon

This page covers stig. For the independent board server, see [board.md](board.md).

Part A is the contract of `mascc daemon`, the background runner (normative). Part B points to the contract of `mascc serve`, which is [grpc.md](grpc.md).

## A. `mascc daemon` today: the background runner

`mascc daemon --txn <id> [--done] [--json]` is not a server. It is a short-lived process that one hook starts for one transaction. Reference: crates/cli `src/cmd/daemon.rs`, crates/stig/hooks `automation.rs`.

**When the hook starts it.** At a *boundary* of the work, when the transaction has commits that are not on the target. Which signals count is set by `automation.boundaries`: `manual` (the agent committed), `assisted` (also: a test command passed after writes, a subagent finished, a task was completed), `autonomous` (also: a turn ended; mascc commits the uncommitted work itself). The hook also starts it with `--done` when a session (or subagent) in the transaction's workspace ends.

**What it does.** It runs once per signal:

- a *readiness probe*: a dry run of the landing that leaves no trace in the landing history. With `automation.ready_check: validate` (default) it skips `landing.setup` and the checks. It tells the agent whether its committed work would land, and why not.
- a *landing*: a real landing, which waits out deferrals as `mascc land --wait` does and never resolves a merge conflict.

It lands when `automation.landing` is `auto`, or `on-done` (default) and started with `--done`; otherwise (`manual`, or `on-done` without `--done`) it probes. The result goes to the agent as a notification (kind `landing`) and into a `ready` or `auto` row of `txn_event` (what `mascc status` shows).

**How.** The hook spawns the mascc program again with `daemon --txn <id> [--done]`, detached, cwd = the workspace root, stdin closed, stdout and stderr appended to `<state dir>/auto/txn-<id>.log`. The hook does not wait for it.

**One runner per transaction.** The lock is the file `<state dir>/auto/txn-<id>.lock`, created exclusively, holding the runner's pid. A lock whose pid is not alive is stale and is taken over. A start while a runner is alive does not start a second one: it writes `<state dir>/auto/txn-<id>.again` (content `done` for a `--done` start, else empty), and the running one runs once more when it finishes (a `done` flag is never downgraded). So does a runner that was started but finds the lock taken (two hooks both saw no runner and each started one): it leaves the flag for the one that won, and exits. The runner releases the lock, then checks the flag once more, to not miss a signal that came in between.

**`MASCC_DAEMON`.** Unset (or any other value): start in the background. `off`: record the boundary, start nothing. `sync`: run the runner in the foreground, to completion, before the hook answers (for tests).

**Lifetime.** It exits when no flag is left. Exit codes: 0 (done, or another runner holds the lock: then `--json` prints `[{"action": "busy", "pid": <pid>}]`), 1 (mascc not enabled; an error, which is also written to the state directory's error log), 2 (wrong usage: an unknown option, `--txn` missing or not a positive integer). With `--json` it prints the list of outcomes `[{ action: 'skipped' | 'probed' | 'landed', reason, result? }]` (`result` is a `LandResult`, [sdk.md](sdk.md)).

**Which program.** The hook starts its own executable. The lock, flag and log file names above are internal (not contract), except that only one runner per transaction may run at a time.

### The background fetch of other branches

The outer level ([cli.md](cli.md#mascc-branch)). In a repository whose state directory has `branches/` (`mascc branch publish`, `private` or `fetch` ran once), at every hook event, when neither `branches/news.json` nor `branches/fetch.started` was written in the last `branches.fetch_interval` (default 5 minutes), the hook touches `branches/fetch.started` and starts `mascc daemon --branches` as it starts the runner (detached; `MASCC_DAEMON` `off`: not at all; `sync`: in the foreground), its output appended to `<state dir>/auto/branches.log`. The hook itself never fetches: it costs it two file times. The runner takes `branches/fetch.lock` (a lock older than ten minutes is stale), runs `mascc branch fetch` once with `branches.remote` (which also publishes this machine's sources that moved, and may ask `gh` when `branches.pull_requests` is `gh`), and exits; an error goes to the error log. The warnings it queues are delivered at the agents' next step. `branches.fetch_interval: off`: no background fetch.

### Detached processes

The processes a hook starts detached (in a process group of their own, so that they outlive it): the runner (`mascc daemon --txn`), the background fetch (`mascc daemon --branches`), and a clone's background process (`mascc workspace publish --background`: its publisher, or its forwarding process when it is joined to a coordinator on another machine, [grpc.md](grpc.md) "The forwarding process"). Reference: crates/stig/hooks `detached.rs`.

- **Listed.** Each writes `<state dir>/procs/<pid>.json` (`pid`, `kind`: `runner`, `branches`, `publish`, `forward`; `args`, `cwd`, `started`, `watching`) when it starts and removes it when it ends; `mascc status` lists the ones whose process still runs ("Running in the background"; `background` in `--json`, [schemas/status.json](schemas/status.json)) and drops the files of the others. A forwarding process registers in its clone's state (`<clone git dir>/mascc-remote/procs`).
- **A lifeline.** Each notes what it works for as it starts: the repository's git directory and its store (`state.db`); a publisher also its clone's `.git`, a runner its work's workspace, a forwarding process its clone's `.git` and git directory. Every 2 seconds (in its waits too) it looks again, and when one is gone or replaced by another (a worktree removed and made again at the same path: another file by its device, inode, birth time and, on Linux, inode generation, since Linux gives a new directory the inode a removed one freed; a Linux filesystem that keeps no generation, such as tmpfs or overlayfs, may not tell the two apart when it reuses an inode at once) it writes why to `errors.log` (`mascc (pid <pid>): exiting: <path> is gone`, when the state directory is still there) and exits. A runner leaves its lock then (its pid is dead: the next start takes it over).
- **Not for ever.** A publisher whose pushes keep failing gives up after 10 minutes with no new request from the hooks (logged); the next write starts another one.

## B. `mascc serve`

`mascc serve` (crates/stig/server), the long-running server of a store, is specified in [grpc.md](grpc.md): running it, its socket `<state dir>/grpc.sock`, revisions, leases, watch, compare-and-swap, the calls of the mascc.v1 gRPC service, errors, and what the hook does with a server.
