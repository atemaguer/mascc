# Operating mascc

## Choose the deployment

For task queues, requests and decisions, start with the [board](board.md). For agents working on Git-tracked files, choose a stig deployment below. If your system uses both, plan backups for each store and keep the mapping between board tasks and stig work in your application.

| Stig deployment | What reaches another participant | What happens while disconnected |
|---|---|---|
| Worktrees on one machine | One store orders recorded hook and SDK accesses by revision. | Local checks still work while the machine has the repository and store. |
| [One coordinator](several-machines.md) with clones or [gateways](sandboxes.md) | Hooks forward recorded accesses. SDK clients call the coordinator. Event visibility depends on policy and caller. | A clone can queue hook events. A synchronous RPC can fail. Verify the last accepted revision after reconnecting. |
| Independent stores with git log exchange | Experimental. Stores apply each host's log in sequence. Delivery, content and cross-host ordering have [limits](../spec/gaps.md#distributed-coordination-the-log-distributedmd). | Each host acts on its own view until exchange. An unseen remote edit cannot block a local landing. |
| [Branch summaries](several-people.md) | Published summaries of branches. No live transaction stream. | The last fetch can be stale. Fetch again before integration. |

A board is a separate service. Use SQLite with a single local server or a [Postgres-enabled build](install.md#a-build-with-postgres) for shared servers. The release binary reports capabilities through `mascc version --json`. Check for `board-postgres` before configuring a database. For remote users configure [tokens and grants](board.md), keep administrative sockets local and use a separate project for recovery exercises.

## Verify a first landing

Use a disposable repository with a commit on `main` and no existing policy. Run the following in its root. The example deliberately fails a test so you can verify the gate before enabling automation.

```bash
mascc setup --landing manual
printf '%s\n' '{"version":1,"landing":{"checks":["test -f ready"]}}' > .mascc/policy.json
git add -f .mascc/policy.json
git commit -m "Require ready in every candidate"
mascc policy show --target main
mascc worktree new example
cd ../"$(basename "$PWD")".worktrees/example
echo hello > example.txt
git add example.txt
git commit -m "First candidate"
mascc land --dry-run
```

Expect a rejection naming `test -f ready`. Confirm `main` has not moved. A dry run **executes** the configured commands in the candidate. Only use commands and repositories you trust.

```bash
touch ready
git add ready
git commit -m "Satisfy the check"
mascc land --dry-run
mascc land
```

In a real repository replace the example with your build and test commands. Review the committed policy on the integration branch and the machine's local file (`mascc store path --dir`, then `policy.json` inside that directory). Local overrides win. If the preview shows zero configured checks, built-in validation can still run, but no project tests are required. Keep independent CI. To opt into landing at session end run `mascc setup --landing on-done`. Switch back with `mascc setup --landing manual`.

## Monitor and recover

| Symptom | Check | Action |
|---|---|---|
| Candidate rejected | `mascc status --json`, `mascc check --json` and `mascc land --dry-run --json` | Read the reason, blocking findings and command results. Resolve the conflict or test failure before retrying. |
| Missing or delayed warning | `mascc status --verbose`, hook installation, policy, scope and last synchronization | Verify the workspace, owner and session. Updating a privacy policy while serving requires a recorded revision for historical replay. Run `mascc policy reload` and verify success before accepting new work. |
| Subscriber falls behind | Stream gap or compacted revision | Resume Events from its gap cursor. For a compacted Watch, read state again and watch from the new revision. Persist cursors after processing, and tolerate replay. |
| Too many subscribers | gRPC `RESOURCE_EXHAUSTED`, active streams, threads, descriptors, resident memory and claim renewal latency | Close unused subscriptions, use a shared relay and retry with jittered backoff. Stop admitting work if renewals cannot finish before expiry. |
| Growing storage | Track free disk, `du -sh "$(mascc store path --dir)"` and repository object growth | Allow room for a backup and candidates. Schedule [lossless compaction](#compact-a-host-log) and keep monitoring growth. Move to larger storage or pause ingestion before exhaustion. |
| Peer stops syncing | `mascc sync --once` and `mascc status` | Check remote access, identity and log format. Upgrade a reader that reports a newer format, then retry from its recorded position. |

The server admits up to 256 combined stig Watch and Events producers. Watch queues up to 256 messages before backpressure. Board Wait and Events share a separate 256-slot limit per server. Idle board event pumps check cancellation at least once per second under normal storage latency. Wait can hold its slot until timeout. These are implementation limits. Size a deployment by exercising its actual subscribers, event sizes and storage under load. Include stalled readers, disconnections and a reconnect burst. Record p95 renewal time, memory, disk growth, thread count and time to catch up. Do not infer service capacity from the [coordination benchmark](../bench/README.md).

**After an uncertain write**, inspect state before retrying. For an external merge, persist the task key, target and actual merge commit before recording it. If the host crashes, verify that commit is on the target and inspect `mascc state`. If the same attachment is still open, finish with `mascc land --record <commit> --task <key> --target <branch>`. Never repeat the merge just because the acknowledgment was lost. For board work inspect the current claim, token and external effects before settling or retrying. A lease cannot undo an external side effect.

## Upgrade and restore

1. Record `mascc version --json`, the old binary, target refs, pending work, active claims and last processed cursors. Pause writers, hooks, queue consumers and sync on all affected hosts. Stop servers gracefully. Ensure no other process is writing before copying SQLite files.
2. Back up the entire state directory reported by `mascc store path --dir`, including policies, log and object data. Include any external shared store, the repository's common git directory, worktree directories and uncommitted files. For SQLite boards include the whole `$MASCC_HOME/boards/<project>` directory (default home `~/.mascc`), including any WAL files. Secure credentials and TLS keys separately. Encrypt backups and restrict access to captured payloads.
3. For Postgres use a consistent database backup. For a dedicated database, `pg_dump -Fc --dbname="$PGDATABASE" -f board.dump` and `pg_restore --exit-on-error --dbname="$EMPTY_TEST_DB" board.dump` exercise a restore into a fresh database. Use Postgres connection settings without mascc's `schema` option and supply credentials through the database client's credential mechanism. Preserve grants, server configuration and token keys.
4. Restore a copy on an isolated host with the same paths and no connection to production remotes. Never let two copies of one host identity publish. Start the matching version, check SQLite integrity offline, verify target refs, transaction history, task list and cursors, and reconcile expired leases. Then test the proposed upgrade on a second copy. Opening older stores can migrate them.
5. Keep the original snapshot until the new version passes checks. If rollback is needed, stop writers and restore the matching old binary, database and filesystem snapshot together. Reconcile writes since the snapshot before resuming. A downgrade in place can fail on a newer schema.

Run `scripts/first-run.sh "$PWD/target/release/mascc"` from a checkout for a disposable local drill. It tests a failing gate, an offline copy and restoration of an unfinished worktree, a completed task and an active claim. With a Postgres-enabled binary and the PostgreSQL server tools on PATH, append `--postgres` for an isolated dump and restore into a new database. Repeat on staging with your actual topology.

## Compact a host log

Stop sync, take an offline backup and upgrade all processes using the store together. Opening it with this build migrates it to schema 20. An older binary needs its matching pre-upgrade snapshot. Use the original host identity. For an independent Git publisher, save a mirror including `refs/mascc/` before replacing any refs.

1. Run `mascc sync compact --json` locally. It works without a remote. It compresses this host’s payloads from 256 bytes through 4 MiB when compression saves space. Each replacement is verified. An interrupted run can be repeated. `payloadBytesSaved` measures payloads only. SQLite may reuse free pages without shrinking the file.
2. For a Git publisher, run `mascc sync --once` and check for errors. If you control the remote and it allows replacing the host log, run `mascc sync compact --remote origin --json`. This explicitly replaces the publisher’s log ref under a lease. Other hosts, work in progress and integration branches keep their refs. The command never pushes local-only payloads. Command and bundle transports do not support this step.
3. Save the reported old and new tips when they change. If the lease fails, inspect the publisher identity and current tip, run ordinary sync, then retry. If the remote rejects rewriting history, leave the existing log in place. Do not force the update. Exit 75 means sync is busy.
4. Sync a previously disconnected peer and verify the expected work and event sequence. Resume writers. Allow normal Git garbage collection to reclaim unreachable objects. Keep monitoring disk usage. All event history remains replayable, so storage still grows over time.

## Exercise subscriber load

From a checkout with a release binary, run `uv run --locked --project sdk/python python scripts/soak.py --seconds 600 --readers 32`. Set `MASCC_BIN` to an absolute candidate path to test a different binary. The test uses a disposable SQLite board, real leases and one client connection. It reconnects readers every ten messages, verifies every item and cursor, restarts the server and settles the original claim after replay. Each JSON line records a sample or the final summary.

The default checks fail at 512 MiB resident memory, 384 threads, 1,024 descriptors or a five-second renewal. These are regression thresholds for the drill. They do not establish capacity for your deployment. Repeat with the expected duration and concurrency, and separately exercise network clients and your Postgres topology in staging.
