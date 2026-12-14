# Rust crates

mascc (Multi-agent System Concurrency and Coordination) is a suite of concurrency and coordination tools for multi-agent
systems. It has two tools, each usable on its own: stig, coordination through the shared work, and the board,
coordination through communication. This page is the map of its Rust code.

This cargo workspace builds one binary, `mascc`, plus the bench binary `mascc-bench` and the library crates below. It
is laid out as the suite is: two tools on a few shared parts.

- `crates/shared/`: the parts both tools use (`mascc-kernel`, `mascc-identity`, `mascc-proto`); they depend on neither tool.
- `crates/stig/`: stig, mascc's tool for coordination through the shared work (the `mascc-stig-*` crates).
- `crates/board/`: the board, mascc's tool for coordination through communication: `mascc-board` and `mascc-board-server`.
- `crates/cli`, `crates/conformance`, `crates/bench`: the `mascc` binary, the conformance suite and the bench.

A board crate depends on no stig crate and a stig crate on no board crate, and nothing in mascc joins the two: only
`mascc-cli` hosts both, each behind a cargo feature (`awareness`, stig's commands; `board`, the board's), and the
command of one never calls into the other.

**Shared: the parts both tools stand on (they depend on neither tool)**

| Crate | Directory | What |
|---|---|---|
| `mascc-kernel` | [crates/shared/kernel](shared/kernel) | the storage kernel, which depends on no other mascc crate: the `Store` trait (an ordered event store per tenant: one gapless revision per write transaction, records and streams with expectations, compare-and-set, idempotency keys, leases with fencing tokens and their reaper, a notify hint and `wait_from`, compaction), migrations per component, the SQLite and in-memory backends, the backend-neutral suite (`suite`, `store_suite!`), the CloudEvents-shaped `Envelope` |
| `mascc-identity` | [crates/shared/identity](shared/identity) | identity for the board and the hosted service, depending on no other mascc crate: tenancy (organisation → project; `Project::local`), principals (person, service) and actor profiles (`fx via ada`, which only narrow), channel patterns (exact, `dev/`, `*`), verbs, capability maps with an exact intersection, project keys (`SigningKey`, Ed25519 by ring) minting short-lived tokens that a `Keyring` of public `KeyRecord`s verifies (expiry by the verifier's clock with a skew allowance; a token never allows more than its key), grants (`Grants::check` and `explain`: the most specific pattern, then the closest principal; local allow-all until a grant is set), and `host`: tokens a host system mints per attempt of its agents |
| `mascc-proto` | [crates/shared/proto](shared/proto) | the mascc.v1 definition (proto/mascc/v1, spec/grpc.md), stig's, and in `board` the mascc.board.v1 definition (proto/mascc/board/v1, spec/board.md §10.1), the board's, as Rust: the messages (prost), the `Mascc` service's client and server (tonic), generated at build time with a vendored protoc; the error detail (`error_status`, `error_of`), `OPTIONS_METADATA`, `AUTHORIZATION`, the identity metadata a gateway adds (`IDENTITY_USER`, `IDENTITY_AGENT`, `IDENTITY_SANDBOX`), `Address` (`unix:<path>` or `<host>:<port>`), `connect_unix`, `connect_tls` and `tls_endpoint` (tonic with rustls and ring). No mascc logic |

**stig: coordination through the shared work**

| Crate | Directory | What |
|---|---|---|
| `mascc-stig-core` | [crates/stig/core](stig/core) | types (findings, accesses, the row shapes), policy (parsing, `rules`, `isolation`), diagnostics, SARIF, line ranges and diffs, the workspace model (`Workspace`, the `WorkspaceKind` contract, the registry of kinds), traced access (`trace`: the optional capability, a parser of strace's output), the `LiveStore` trait |
| `mascc-stig-store` | [crates/stig/store](stig/store) | the `Store` trait; SQLite (WAL, busy timeout) on mascc-kernel's SQLite pieces, the schema and its migrations, revisions, leases, metrics and history queries, `LiveStore` for SQLite; `log`: the host's event log (spec/distributed.md): the store's host, global work ids, the hybrid logical clock, appending entries, work entries logged and imported, a work of another host changed only through its log |
| `mascc-stig-git` | [crates/stig/git](stig/git) | git operations; the `git-worktree` kind of workspace (`git_worktree`: its contract, and creating, adopting and removing git worktrees), the `clone` kind (`clone`: its work-in-progress refs, the landing by push to the shared remote, the sync by fetch, and making, registering and removing clones), the `sandbox` kind (`sandbox`: a clone in a sandbox behind its gateway, with traced access where strace is available) and the kinds this build has (`kinds`); `trace`: file-access tracing with strace (Linux) for a kind with traced access; the landing's candidate checkouts; git hooks, the integration branch, diffs and line ranges |
| `mascc-stig-lang` | [crates/stig/lang](stig/lang) | tree-sitter (native), symbols, interfaces, call sites, name references, shell read and write parsing; `names`: the words of a line and of a change's hunks, and a hunk as a warning shows it |
| `mascc-stig-check` | [crates/stig/check](stig/check) | validation (snapshot isolation), the rules, the landing check; `branches`: the outer level: a branch's summary (`refs/mascc/obs/<branch>`, spec/store.md §8), the news of a fetch matched against this machine's branch and open works, the outer landing check at branch grain; `workspaces`: a transaction's workspace through its kind (its content, head, status, and the target its kind lands on) |
| `mascc-stig-live` | [crates/stig/live](stig/live) | live warnings at hook time, uncommitted reads (peeks), sync (also judged for a clone of another machine, whose hook merges), write locks (`check_lease`, `locks_against`), privacy between users (`privacy`: `warn.other_users`); `names`: live warnings judged by names (any text file: lines near the agent's reads and writes, the change's words in lines it wrote; the repository's too-common words); `envelope`: what a warning carries besides its text (made at delivery); `signals`: delivery levels, the token budget, subscriptions and the SDKs' filter (the policy's `signals`); `events`: the repository's event stream (spec/grpc.md "Events"), read from the store's rows by a `Reader` (replay from a revision, then the new rows; coalescing; `signals.events` privacy), for `mascc serve`'s `Events` and `mascc events` |
| `mascc-stig-hooks` | [crates/stig/hooks](stig/hooks) | the hook handler (Claude Code, Codex), hook settings, Codex's sandbox block, workspaces (the store side), shared checkouts, automation, the client side of `mascc serve` (the socket, the hook's `Hook` call); `remote`: a clone on a machine without the coordinator (its hook's local queue and news cache, its forwarding process, `mascc workspace join`); `hook::apply_forwarded`: the coordinator's side of a forwarded event; `log`: the hook's side of the host's event log (spec/distributed.md): hook events logged in the forwarded-event format, batches exported and applied (`mascc sync export|apply`); `sync`: `mascc sync --once` and the daemon over refs under `refs/mascc/` of the shared remote (the store's object database `objects.git`, the transports `git`, `command` and the host's `--refs-in`/`--refs-out`/`--ack`, the remote's identity `store.json`, the sync lock, `rehost`, `push_now` at a turn end, a prepare and a landing); `trace`: a shell call's traced accesses joined to its own at PostToolUse (`tracer`: `MASCC_TRACE_DIR`'s or the kind's; `add`; `policy_at`) |
| `mascc-stig-sdk` | [crates/stig/sdk](stig/sdk) | mascc as a library (spec/sdk.md, docs/sdk.md): `Transaction` with `begin`, `observe`, `invalidations`, `validate`, `prepare`, `commit`, `abort`, `read`, `sync`; a `Backend` that works on the store in this process (`local`) or talks to `mascc serve` over gRPC (`client`); `wire`: the SDK types as mascc.v1 messages and back |
| `mascc-stig-server` | [crates/stig/server](stig/server) | `mascc serve` (spec/grpc.md): the Unix socket server on `<state dir>/grpc.sock`, and with `--listen` the TCP listener with TLS (`tls`: tokio-rustls with ring, `--tls-init`'s self-signed pair) and bearer tokens (`tokens`), and its mascc.v1 gRPC service (`server/grpc.rs`: the `Gate` that names the caller's user, the owner checks), leases, watches, the event stream (`Events`: one thread and store connection per subscriber, a bounded channel, a gap when it is full), compare-and-swap, the SDK's operations, the hook's events, and the forwarded events of clones of other machines (`server/forward.rs`: `Forward`, `News`) (tokio, tonic, hyper: here, in mascc-stig-sdk's client and in the hook's call only). `gateway`: `mascc gateway`, a sandbox's one link out (spec/grpc.md "Gateways"): its configuration (`config`), the gRPC relay to the coordinator with the gateway's token and the sandbox's identity, the git relay (`git`: `upload-pack` and `receive-pack` on the shared remote, a push's refs), the log (`log`), and the git remote helper `git-remote-mascc` (`helper`); a gateway's tokens are `role: gateway` in `tokens`, and `server/grpc.rs` `identify` believes their identity metadata, and no other token's. `examples/hook_wire.rs`: the hook's event sent to a server from a fresh process, timed; with `--kinds`, `mascc hook` timed in a git worktree, in a clone, in a clone on another (simulated) machine, and in a sandbox behind a gateway. `mascc daemon` (the background runner) is in mascc-cli |

**The board**

| Crate | Directory | What |
|---|---|---|
| `mascc-board` | [crates/board/core](board/core) | the board's core (spec/board.md §2–§9) as a library on mascc-kernel's `Store`: channels, threads and items, labels with compare-and-set, typed data on registered schemas, idempotent and conditional writes, the event log (read, threads, events, wait with filters), grants and tenancy (through mascc-identity), metering, tasks and claims (readiness, leases with fencing tokens, the reaper) and inboxes. Depends on mascc-kernel and mascc-identity only; nothing of stig |
| `mascc-board-server` | [crates/board/server](board/server) | `mascc board serve` (spec/board.md §10): the mascc.board.v1 `Board` service over mascc-board for one project, on its socket (`<home>/boards/<project>/board.sock`) and, with `--listen`, over TCP with TLS and tokens signed by the project's key (`keys`, `tls`); its parts in files of their own (`core`, `tasks`, `inbox`); `client`, the connection the command line uses. Depends on no stig crate |

**Binaries and tests**

| Crate | Directory | What |
|---|---|---|
| `mascc-cli` | [crates/cli](cli) | the `mascc` binary: argument dispatch and the commands, stig's (`cmd/`, feature `awareness`) and the board's (`board/`, feature `board`; `board/child.rs`, its own rule for `task run`'s child) (`cmd/branch.rs`: `mascc branch` publish, fetch, check and show, the background fetch, status's "Other branches"); run as `git-remote-mascc`, it is the git remote helper |
| `mascc-conformance` | [crates/conformance](conformance) | the black-box conformance suite (tests/*.rs) and its harness: the sandbox, agents, the store by SQL, the golden traces' format, recorder and replayer, a gRPC client generated from proto/. It does not depend on the other crates. See [conformance/README.md](conformance/README.md) |
| `mascc-bench` | [crates/bench](bench) | the `mascc-bench` binary: `sim`, `live`, `report`, `trace record\|scripted\|replay\|shim`, `land-speed`. See [bench/README.md](../bench/README.md) |

Build and test:

```
cargo build --release -j 4 --workspace --all-targets
cargo test --release -j 4 --workspace --exclude mascc-conformance
cargo clippy --release -j 4 --workspace --all-targets -- -D warnings
lockf -k ~/.cache/mascc-conf-rs.lock cargo test --release -j 4 -p mascc-conformance
```

The conformance suite runs `target/release/mascc` (or the program `MASCC_BIN` names), so build it first.

### Tests and machine load

The tests run on a shared machine, often at load average 30 to 200, and must pass there. A test that bounds wall
time bounds it only where load can't fail it: a lower bound, or an upper bound with slack that no load plausibly
reaches (a wait that should be 50 ms is held under 1 s, a timeout's escalation is checked by the signal that ended the
process). A test of what a time budget *does* runs with a generous budget (the conformance sandboxes' sync limits, see
[conformance/README.md](conformance/README.md)); the budget itself is tested with values load can't
change (0, or a step that never ends).

### Tests that measure speed

These protect against performance regressions. A busy machine fails them without one, so they are `#[ignore]`d and
not in the default run. Run them on a quiet machine (load average under about 4), for example before a release or
after a change to the hook, the parser or the landing check:

```
cargo test --release -j 4 -p mascc-stig-lang --test unit_symbols -- --ignored          # parsing: < 50 ms per 900-line Python file
cargo test --release -j 4 -p mascc-bench --test land_speed -- --ignored          # land --dry-run of a 30-file branch: < 30 s (about 4 s)
lockf -k ~/.cache/mascc-conf-rs.lock cargo test --release -j 4 -p mascc-conformance --test hook_record -- --ignored   # hook latency: median < 250 ms
lockf -k ~/.cache/mascc-conf-rs.lock cargo test --release -j 4 -p mascc-conformance --test serve_grpc -- --ignored    # the same with a server (the Hook call)
target/release/examples/hook_wire --kinds --n 200 --gap-ms 50       # mascc hook by kind: worktree, clone, clone of another machine, sandbox
```

### Tests that need Linux (file-access tracing)

Traced access (spec/hooks.md §11) runs commands under strace, which only Linux has. The default run tests it with
recorded traces (mascc-stig-core `trace`, mascc-stig-git `trace`, mascc-stig-lang `tests/traced.rs`, mascc-conformance
`tests/traced.rs`). The tests that run strace for real are `#[ignore]`d; this script runs them in a Linux container
(Docker; `--network none`, `--rm`, an unprivileged user with no capabilities), and with `--overhead` measures the cost:

```
scripts/trace/container-test.sh              # mascc-stig-git trace (6) and conformance tests/traced.rs (6), with strace
scripts/trace/container-test.sh --overhead   # also the Python SDK's tests with and without tracing, and the hook
```

## The `mascc` binary

`mascc <command>` runs the command if it is one of `mascc --help`'s list (main.rs `COMMANDS`; `cmd::run` has a branch
for each). An unknown command prints `mascc: unknown command '<name>'` and the usage, and exits 1. `mascc <command> --help` prints `help/<command>.txt`.
`hook` is handled first, before anything else is set up, because it runs at every tool call of every agent.

## Public API

Dependencies: `mascc-stig-core` ← `mascc-stig-store` (which also depends on `mascc-kernel`), `mascc-stig-git`, `mascc-stig-lang` ← `mascc-stig-check`, `mascc-stig-live`,
`mascc-stig-hooks` ← `mascc-stig-sdk`, `mascc-stig-server` ← `mascc-cli`; `mascc-proto` (no mascc dependency) ← `mascc-stig-hooks`, `mascc-stig-sdk`, `mascc-stig-server`. mascc-stig-lang depends on mascc-stig-core only (no store, no git):
the store reaches it through the `LiveStore` trait. Workspace `rust-version` 1.90 (tree-sitter 0.27).

### mascc-stig-core
- `types`: the constants (`HOOK_MARKER`, `AGENT_KINDS`, the hook event lists, `META_RAW_CAPTURE`, `WRITE_TOOLS`,
  `CALL_STATUSES`, `ACCESS_MODES`, `TXN_STATUSES`, `TXN_EVENT_KINDS`, `FINDING_KINDS`); findings: `Severity`, `Finding`
  (`new`, `to_json`), `Other`, `Caller`; accesses: `AccessMode` (read, write, predicate, exec, peek; `as_str`, `parse`),
  `ResourceKey` (`file`, `predicate`), `AccessRecord` (`new`; serde camelCase), `FileSnap`, `PreState` (serde as
  `call.pre_state_json`), `Coverage` (`to_json`); the row shapes, field names = column names, status/kind columns as
  text: `SessionRow`, `CallRow`, `AccessRow`, `ResourceRow` (`key`), `TxnRow` (`task_key_or_id`), `TxnEventRow`,
  `WorkspaceRow`, `NotificationRow`, `NewNotification`; and the write/lookup arguments `CallPre`, `CallEnd`,
  `FoundCall`, `RawPayload`. The common ones are re-exported at the root.
- `ranges`: `Range = (i64, i64)` (1-based, inclusive; `(p, p-1)` is "before line p"), `EditRange`, `count_lines`,
  `line_at`, `span_lines`, `find_all`, `edit_ranges`, `read_range`, `patch_ranges`.
- `linediff`: `changed_ranges`, `split_lines`. `patch`: `PatchOp`, `PatchFile`, `parse_patch`, `patch_text`.
- `live`: the `LiveStore` trait (what mascc-stig-lang's `LiveSymbols` reads) and its rows `LiveAccess`, `LiveWrite`, `RowMode`.
- `workspace`: the workspace model. `Workspace` (`id`, `repository`, `kind`, `machine`, `locator`;
  `is_here`, `short_name`), `derive_id` (`ws-` and 16 hex digits of sha1(kind, machine, locator)), `this_machine`
  (`MASCC_MACHINE`, else `DEFAULT_MACHINE` = `local`). The contract every kind fulfils, `WorkspaceKind`: identity
  (`id`, `resolve`, `at`), snapshot and content (`content`, which gives a `Content`: `read`, `read_text`, `blob_oid`,
  `exists`, `modified_ms`, `describe`, `head`, `base`, `changed_since`, `hunks_since`, `all_hunks_since`, `status`,
  `snapshot`, `list_files`, `grep`), sync (`sync`, giving a `SyncOutcome`; `busy`), land (`target`, giving a `Target`:
  `name`, `tip`, `swap` → `Swap`) and liveness (`exists`). `Registry`, and the process's one: `register`, `kind`,
  `kind_names` (mascc-stig-git puts `git-worktree` and `clone` in it). `Hunk`, `SkipReason`, `ContentError`. The contract also has `Content::branch` and `branch_reflog` (a clone's, published), `WorkspaceKind::fetch` (the sync's first step), `publish` (giving `Published`) and `is_main_checkout`; `CLONE`.
- `trace` (spec/hooks.md §11): the optional capability of a kind,
  `WorkspaceKind::traced_access` → an `AccessTrace` (`accesses(&TracedCall) → Option<Vec<TracedAccess>>`: path, `TraceOp`
  read/write/remove, byte ranges or `whole`, pid, program); `parse_strace` (strace's `-f -y` output → accesses, no I/O),
  `strace_args`, `STRACE_SYSCALLS`, `normalize`.
- `policy` (`Policy`, `load_policy`, `default_policy`, `layer_policy`, `validate_policy`, durations, globs;
  `WorkspacePolicy::for_kind`: `workspaces.kinds.<kind>`; `trace_ignore`, `trace_ignored`, `DEFAULT_TRACE_IGNORE`), `rules` (`resolve_rules`, `rule_on`, `level_of`,
  `apply_rules`, `blocks`, …), `diagnostic` (text and SARIF), `agent` (`agent_label`), `home` (state dir, repo key,
  `blob_oid`, `sha1_hex`), `json` (JSON as JavaScript's `JSON.stringify` writes it), `clock`, `env`.

### mascc-stig-store
- `Store` (trait) and `SqliteStore` (`open`, `open_existing`, `with_tx`, `conn`, `one`, `upsert_session`, `user_version`),
  `StoreOptions`, `StoreError`, `SCHEMA_VERSION`, `STORE_BUSY_MS`, `with_file_lock`, `expired_sql`.
- On mascc-kernel's SQLite pieces: opening and pragmas, the write transaction (`immediate_with`; the awareness
  `revision` row stays mascc-stig-store's), the file lock, and the migration runner: the schema is the kernel component
  `awareness` (`COMPONENT`, `awareness_component`, version N = `MIGRATIONS[N-1]`) whose version is kept in
  `PRAGMA user_version` (`VersionSlot::UserVersion`), so a store is the same file as before and has no kernel table.
  The busy wait cut to the hook's deadline and `StoreError` stay in mascc-stig-store.
- Workspaces (spec/store.md §7, schema v14): every transaction, session, call and access names its workspace by id
  (`workspace_id`); the `workspace` table has one row per workspace (`record_workspace`, `see_workspace`,
  `get_workspace`, `find_workspace`, `list_workspaces`, `all_workspaces`, `mark_workspace_removed`); the view
  `txn_workspace` is a transaction with its workspace; `CALL_AT`, `ACCESS_AT`, `SESSION_AT` give display queries the
  locator; `repository_of`. Migration 14 computes ids with the SQL functions `mascc_workspace_id` and
  `mascc_repository` that the opening process defines.
- The trait: `transaction`, `schema_version`, `current_revision`, `get_meta`/`set_meta`, `get_session`, `get_txn`,
  `list_txns`, `open_txn_for`, `insert_txn_event`, `set_txn_status`, `insert_lifecycle`, `enqueue_notification`,
  `renew_lease`; workspaces (above); capture:
  `insert_call_pre`, `find_call`, `complete_call`, `upsert_resource`, `insert_access`, `insert_raw`; deliveries:
  `pending_notifications`, `mark_delivered`, `track_deliveries`, `record_hook_time`. Lookups several modules share:
  `get_call`, `call_txn`, `get_access`, `call_accesses`, `txn_accesses`, `get_resource`, `find_resource`, `open_txn_in`,
  `open_txn_on`, `txn_events`, `last_txn_event`, `txn_calls`, `txns_of_task`, `delivered_live_notices`.
- `LiveStore for SqliteStore` (module `live`). `FromRow` reads mascc-stig-core's row shapes from a `rusqlite::Row`;
  `value_of` gives a column as a JSON value.
- `log` (spec/distributed.md, store.md §9): `store_host`, `tick` (the HLC), `append`, `record_applied`, `entries`, `last_seq`, `global_id`, `txn_of_global`, `import_txn`/`import`, `with_applying`/`applying`, a work's current host (`current_of`, `take_over`, `release`, `stale`); `Entry`.
- `lease` (`lease_of`, `expire_leases`, `release_reservations`, `prepared_state`, `reader_notices`, …), `metrics`,
  `history`, `land`, `shared`.
- SQL that only one module needs goes with that module, through `SqliteStore::conn()`, in that module's crate or in a
  mascc-stig-store file of its own (as `metrics` and `history` are). It is not in the `Store` trait.

### mascc-stig-git
`kinds` (the kinds this build has: `get`, `of`, `local`, `local_id`, `id_at`, `here_at`, `local_status`, `names`, `content`, `exists`, `publish`), `clone` (the `clone` kind, `CloneKind`: `config_of` (the clone's `[mascc]` config section), the index `clones.json` (`index`, `update_index`), `wip` (publishing: `publish`, `publish_now`, `take_in`; reading: `current`, `published_oid`, `WipContent`: content read from the work-in-progress commit through the read cache, `Meta`), `background` (the requests a hook makes of the clone's background process, its lock, `ensure`), `remote` (`RemoteTarget`: the target as the remote's branch, which the main checkout's follows, merging a diverged main checkout's commits; `target_for`, `ls_remote`, `fetch_ref`), `create` (`create`, `adopt`, `remove`, `shared_remote`)),
`git_worktree` (the `git-worktree` kind, `GitWorktree` and its `Files`: the only module that knows a workspace can be a
git worktree; `create` (create, remove, prune, adopt), `files` (the per-worktree hook files), `link` (is the folder
still a working worktree of the repository: `check`, `check_history`, `LinkBreak` and its sentence, code
`workspace-broken`), `sync` (`bring_in`),
`target` (`LocalTarget`, the lock waits), `list_worktrees`, `worktree_lock`), `candidate` (the landing's candidate
checkouts), `git`/`git_maybe`/`run`, revisions, hunks and merge bases (`git`), `gitinfo` (`find_repo`, `locate`,
`main_root`, heads), `target` (the integration branch, `foreign_base`), `githooks`, `udiff` (`file_diff`, `hunks`,
`counts`), `hash` (`stable_json`, `sha1_hex`; `blob_oid` is mascc-stig-core's), `lock` (`with_file_lock`), `batch`,
`trace` (`exec`: a command under strace, its header and trace in a trace directory; `StraceDir`: the `AccessTrace` of
a trace directory, which finds a call's trace by `MASCC_CALL` or its command, claims it with a rename, parses and
removes it), `context` (`RepoContext`: `workspace_at`, `here`, `here_root`, `workspace_of`, `workspace_ids`; resolved inside a clone, the coordinator's repository with `in_clone`, and `clones` from the index). `ranges`, `linediff`, `patch` are re-exports of
mascc-stig-core's. `tests/udiff_parity.rs` compares the diffs with a frozen fixture of reference answers;
`tests/kind_boundary.rs` checks that the logic crates read workspaces only through their kind.

### mascc-stig-lang
See [stig/lang/README.md](stig/lang/README.md): `parse`, `symbols`, `references`, `livesymbols` (`LiveSymbols` over
mascc-stig-core's `LiveStore`), `callers`, `shell`, `extract` (`capture_pre`, `watch_files`, `capture_accesses`, … producing
mascc-stig-core's `AccessRecord`/`PreState`; `merge_traced`, `TraceSources`, `byte_lines`: a call's traced accesses as reads and
writes, merged with the parsed ones), `js`; `ranges`, `linediff`, `patch` re-exported from mascc-stig-core.

### mascc-stig-sdk
`open`, `Mascc` (`begin`, `format`, `with_backend`), `Transaction` (`observe`, `invalidations`, `validate`, `prepare`,
`commit`, `abort`, `read`, `sync`), the option and observation types (`types`), `Error`, and the `Backend` trait with
`local::Local` and `client::Client`. The contract is spec/sdk.md.

### mascc-proto
`v1` (the generated messages, `v1::mascc_client::MasccClient`, `v1::mascc_server`), `FILE_DESCRIPTOR_SET`, `OPTIONS_METADATA`,
`ERROR_TYPE_URL`, `RpcStatus` (google.rpc.Status, generated from proto/google/rpc/status.proto), `status_code`, `error_status`, `error_detail`, `error_of`, `Address` (`unix:<path>`), `unix_endpoint`,
`connect_unix`. Built with `tonic-prost-build` and `protoc-bin-vendored`: no protoc or buf on the machine.

### mascc-cli
The `mascc` binary (no library API): main.rs `COMMANDS` and `cmd/` (one module per command).
