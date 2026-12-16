# The store

stig uses one SQLite database per repository. Its workspaces, hook processes, repository commands and background runner (`mascc daemon`) share that file. The [board](board.md) has a separate store. This file says where it is, what is in it, how processes share it, and which parts other tools may read.

Words: **MUST** is a requirement on any build of mascc; **contract** means that other programs may depend on it; **internal** means that a build may change it freely.

## 1. Location

### 1.1 The state directory

```
<home>/repos/<key>/
```

- `<home>` is `$MASCC_HOME` if it is set and not empty. Otherwise it is `$HOME/.mascc` (if `HOME` is unset or empty: `/.mascc`; a host that starts mascc without `HOME` finds no repository set up, and the error says so: [hooks.md](hooks.md) §7 "Not set up").
- `<key>` is `<project>-<id>`:
  - Take the repository's **git common dir** (`git rev-parse --git-common-dir`, made absolute). Resolve symbolic links (`realpath`). If that fails, use the absolute path as it is. Call the result `real`.
  - `<project>`: if the last part of `real` is `.git`, the name of its parent directory (`/src/shop/.git` → `shop`). Otherwise the last part of `real` without a `.git` suffix (a bare repository `/srv/shop.git` → `shop`). Every run of characters outside `[A-Za-z0-9._-]` is replaced by one `-`. If the result is empty, `repo`.
  - `<id>`: the first 12 characters of the lowercase hex SHA-1 of `real`, as UTF-8 bytes, with no trailing newline.
  - Example: `real = /private/tmp/x/repo/.git` → `repo-` + `sha1("/private/tmp/x/repo/.git")[0:12]`.

**A shared store** ([distributed.md](distributed.md#a-store-shared-by-several-repositories)): with `$MASCC_STORE` set
and not empty, the state directory of every repository is that directory (absolute); and when `<home>/repos/<key>` is
a symbolic link (`mascc setup --store <dir>`), it is the directory the link names. A workspace's `repository` stays its
repository's `<key>`; its state directory is found the same way (under `$MASCC_STORE`, the store; else
`<home>/repos/<key>`, or the store a link names).

So all workspaces of one clone share one directory, and two clones of one project have two. The directory's **existence** means "mascc is enabled for this repository" (`mascc setup` creates it). A command other than `setup` and `hook` in a repository without it prints `mascc: not enabled for this repo (run \`mascc setup\`): <cause>` to stderr and fails (the cause: where mascc looked and why it found nothing, [hooks.md](hooks.md) §7 "Not set up").

### 1.2 Files in the state directory

| File | Contract? | What it is |
|---|---|---|
| `state.db` (and `state.db-wal`, `state.db-shm`) | yes (see §4) | The store. |
| `repo.json` | yes | `{"commonDir": "<absolute path>", "createdAt": "<ISO 8601>"}`. Written once, when the directory is created; never rewritten. It says which repository the directory belongs to. |
| `objects.git/` | yes ([distributed.md](distributed.md) §5) | The store's own object database, a bare git repository: the sync's log batches and work-in-progress commits, and the other hosts' refs (`refs/mascc/hosts/*`, `refs/mascc/wip/*`: the remote's as last seen). Under `$MASCC_STORE`, also every object mascc makes for a repository. |
| `store.json` | yes | `{"remoteId", "host"}`: the remote the store syncs with and its host, written at its first sync (or setup with a shared store); a later sync or setup of another remote is refused. |
| `sync.lock` | internal | One sync of the store at a time (an exclusive `flock`). |
| `policy.json` | yes | The local (uncommitted) policy. Format and precedence: [policy.md](policy.md). |
| `errors.log` | format internal | Errors that mascc swallowed (a hook never fails the agent). One entry per error: an ISO 8601 time, a space, the message or stack. Its path is in `mascc status --json` (`errors`); its existence is a signal that something failed. |
| `candidates/` | internal | Temporary checkouts of a landing's candidate merge (`txn<id>-<ms>-<attempt>`). |
| `auto/` | internal | The background runner's files: `txn-<id>.lock` (the pid of the runner for that transaction), `txn-<id>.again`, `txn-<id>.log`. |
| `clones.json` | yes (§7.1) | The repository's clones: `{"remote": "<path or URL>", "coordinator": "<main checkout>", "clones": [{"id", "path", "machine", "branch", "target"}]}`. Written (whole, then renamed into place) under `clones.lock` by `mascc workspace new --kind clone`, a registration and a removal. Absent: the repository has no clones. |
| `remote.git` | internal | The default shared remote of the repository's clones: a bare repository (§7.1). |
| `tls/cert.pem`, `tls/key.pem` | yes (§7.2) | The TLS certificate and key of `mascc serve --listen` (made by `mascc serve --tls-init`: self-signed, the directory `0700`, the key `0600`). Clients on other machines trust `cert.pem` as their CA. |
| `tokens.json` | yes (§7.2) | The bearer tokens of `mascc serve --listen`: `{"<token>": "<user>", …}`, private to its owner (`mascc serve --token-add <user>`). |
| `serve.lock` | internal | The running server's lock and pid. |
| `branches/news.json` | format internal | The outer level (§8): what the last `mascc branch fetch` found (the `--json` object of [cli.md](cli.md#mascc-branch) and `fetchedAt`), shown by `mascc status`. The directory `branches/` exists once `mascc branch publish`, `private` or `fetch` ran here: then the hook starts the background fetch ([daemon.md](daemon.md)). |
| `branches/fetch.started`, `branches/fetch.lock` | internal | When the background fetch was last started; the lock of the one running. Its log: `auto/branches.log`. |

If mascc cannot find a repository, `errors.log` goes to `$HOME/.mascc/errors.log`.

### 1.3 How a program finds the store

`mascc store path [--dir]` ([cli.md](cli.md#mascc-store-path)), run in any workspace of the repository:

- prints the absolute path of `state.db` (with `--dir`: of the state directory), followed by a newline, on stdout;
- does not create anything, and works also when mascc is not enabled (it prints where the store would be);
- exit 0; exit 1 if the directory is not in a git repository, or on wrong usage.

`status --json` also prints the directory (`data_dir`) and, when mascc is enabled, the file (`db.path`, with `db.schema_version`), but it does much more work than finding a path. The conformance harness uses `mascc store path`.

## 2. Connections, WAL and locking

Every process that opens the store MUST, in this order:

1. `PRAGMA busy_timeout = 5000` (wait up to 5 s for a lock; switching to WAL itself needs a lock that another process may hold);
2. `PRAGMA journal_mode = WAL`;
3. `PRAGMA synchronous = NORMAL`;
4. migrate (§3).

Rules:

- **Writes are short transactions started with `BEGIN IMMEDIATE`** (take the write lock at the start, so two writers never deadlock on a lock upgrade). A transaction MUST NOT run git, a test command, or another slow step while it holds the lock. The hook has a time budget (see [hooks.md](hooks.md)); a long write would make every other agent's hook wait.
- **Readers** use plain `SELECT`s; with WAL they never block writers and never see a half-written transaction.
- There is no lock file next to `state.db`. The only other locks are the background runner's per-transaction files in `auto/` and, in the git directory, `<git dir>/mascc-refresh.lock` around a sync (internal).
- `SQLITE_BUSY` after the 5 s: a CLI command fails (exit 1 or 2, as its spec says); a hook logs the error to `errors.log` and still exits 0 with no output. The message is `the mascc store is busy: other mascc processes held its write lock for more than <s> s, so nothing was recorded; try again (store: <path>)`, where `<s>` is the time this process actually waited (one decimal under 1 s); a hook whose deadline had already passed, so that it did not wait, says `… held its write lock and this hook's time to wait for it had run out, so nothing …` instead.
- Foreign keys are declared but not enforced (`PRAGMA foreign_keys` is left off). Readers MUST NOT assume a referenced row exists.

**For other tools:** open the file read-only (`mode=ro` URI, or `SQLITE_OPEN_READONLY`), and do not hold a read transaction open for long: a long reader stops WAL checkpoints and the `-wal` file grows. Never write.

## 3. Versions and migrations

- The schema version is SQLite's `PRAGMA user_version`. Today it is **18**.
- On open, if `user_version` is lower than the build's version, mascc runs `BEGIN IMMEDIATE`, reads `user_version` again (another process may have migrated meanwhile), applies each missing migration `v` in order followed by `PRAGMA user_version = v`, then `COMMIT`. On any error it rolls back and the open fails.
- Migrations add (tables, columns, indexes, views) or rewrite values. Every `CREATE TABLE`, `CREATE INDEX` and `CREATE VIEW` uses `IF NOT EXISTS`. A table whose primary key changes is rebuilt with all its columns and rows (version 13 and 14: `workspace`). Version 14 is the one migration that drops columns: those the workspace's id replaces (§7).
- If `user_version` is **higher** than the build knows, the build refuses the store (it was written by a newer build, whose schema it doesn't know): the open fails, before the store is read or written, with `the mascc store <path> has schema version <n>, newer than this build's <m>: it was written by a newer mascc; use that version`. A command prints it as `mascc: <message>` on stderr and exits 1; a hook appends it to `errors.log` and exits 0, recording nothing. The version is read again under the write lock before migrating, so a store migrated meanwhile by a newer build is refused too. (crates/conformance/tests/store.rs.)
- A build MUST be able to open a store written at version 17 by an older version of mascc, and an older build at the same version MUST be able to open it: the schema, not the build, is the contract.

| Version | Change |
|---|---|
| 1 | `meta`, `session`, `txn`, `call`, `resource`, `access`, `lifecycle`, `raw_payload`, `conflict`, and their indexes. |
| 2 | `call.prompt_id`, `txn.policy`, table `txn_event`. |
| 3 | table `notification`; index `access_mode_idx`. |
| 4 | tables `commit_rec`, `gate_check`. |
| 5 | `session.model`. |
| 6 | `txn.task_key`, `commit_rec.cause`, `commit_rec.waits_for_json`, table `reservation`. |
| 7 | table `workspace`. |
| 8 | `notification.hook_ms`. |
| 9 | tables `peek`, `peek_dep`. |
| 10 | `peek.source`. |
| 11 | Finding ids renamed (2026-11-17), in `notification` and `conflict` (`kind`, and `detail_json` when it holds a finding): `resting` → `read_version_mismatch`; `breaks_callers` → `write_skew` with `direction: "outgoing"` (an older `write_skew` gets `direction: "incoming"`); `breach_cross_worktree` / `breach_shared_worktree` → `isolation_violation` with `violation: "cross_workspace"` / `"shared_workspace"`. In `notification`, the key prefixes `live:breaks_callers:` and `check:breaks_callers:` become `live:write_skew_outgoing:` and `check:write_skew_outgoing:`. |
| 12 | Revisions and leases: table `revision`, a revision column next to each event time, and their triggers; `txn.lease_expires_at`, `txn.lease_rev`, index `txn_lease_idx` (§5). |
| 13 | Workspace identity (§7): `txn.machine`, `session.machine` (TEXT NOT NULL, default `'local'`); `workspace` rebuilt with `machine` and the primary key (`machine`, `worktree_root`), its rows and revision triggers kept; `txn_open_idx` on (`machine`, `worktree_root`, `branch`, `status`). Rows of older versions get `'local'`. |
| 14 | The workspace model (§7, 2026-11-24): `workspace` rebuilt with the primary key `id` and the columns `repository`, `kind`, `machine`, `locator`, `owner` (was `session_id`), `created_at` nullable; `workspace_id` in `txn`, `session`, `call` and `access` (their `worktree_root`, and `txn.machine` and `session.machine`, dropped); `txn_open_idx` on (`workspace_id`, `branch`, `status`); index `call_workspace_idx`; view `txn_workspace`. Every row of an older version is a workspace of kind `git-worktree` whose locator is its old `worktree_root` (on the machine its row, or its call's session, named; else `local`), with origin `seen` when mascc did not create or adopt it. Findings: `violation` `cross_worktree` / `shared_worktree` → `cross_workspace` / `shared_workspace`. |
| 15 | The coordinator across machines (§7.2, 2026-11-25): `workspace.user` (TEXT: the user who owns it; NULL for the coordinator's own user, as every row of an older version) and `workspace.forward_seq` (INTEGER NOT NULL DEFAULT 0: the highest event the coordinator applied from the workspace's forwarding process). |
| 16 | A session's harness (2026-12-12): `session.harness` (TEXT: the harness a host named for a generic session, [hooks.md](hooks.md) §12; NULL for every other session and every row of an older version). |
| 17 | Distributed coordination's log (§9, [distributed.md](distributed.md), 2026-12-13): `meta.host` (the store's host: `$MASCC_MACHINE` of the migrating process, `mascc_machine()`, a function it defines); `txn.host` and `txn.host_id` (a work's global id; every row of an older version: the store's host and its own id), the unique index `txn_host_idx`, the trigger `txn_host_insert`, the view `txn_workspace` made again (with them); `revision.hlc` (the store's hybrid logical clock); table `event_log` (the log) with `event_log_rev_idx` and the revision trigger `event_log_rev_insert`; index `notification_delivered_rev_idx` (what one store transaction delivered). |
| 18 | The content policy of a work ([distributed.md](distributed.md#7-content-policy), 2026-12-13): `txn.content`; the view `txn_workspace` made again. |
| 19 | One task key is one work across hosts ([distributed.md](distributed.md#a-works-current-host-built), 2026-12-13): `txn.current_host`, `txn.current_hlc` (NULL in every row of an older version: the work's own host); the view `txn_workspace` made again. |
| 20 | Lossless local compaction adds nullable `event_log.body_zlib`. Existing rows stay readable without packing. |

## 4. Schema (version 20)

Conventions for every table:

- Times (`*_at`, `ts*`) are **milliseconds since the Unix epoch** (INTEGER).
- `id INTEGER PRIMARY KEY` is SQLite's rowid; ids only grow (no `AUTOINCREMENT`, so the id of a deleted last row can be reused). mascc deletes rows only from `meta`; on `abort`, the aborted transaction's undelivered `notification` rows (its warnings are withdrawn); and, when a work's next session takes over the queue of its ended ones, an undelivered `notification` row whose warning that session already has queued (one copy; `notification` below).
- `*_json` columns hold JSON text (or NULL). Their inner shape is internal unless the row below says otherwise.
- Workspaces: every row that says where something happened names a workspace by its id (`workspace_id` → `workspace.id`, §7). For a workspace of kind `git-worktree`, its `locator` is an absolute path as git prints it (`git rev-parse --show-toplevel`), on the machine the row names. Other `path` columns are relative to the workspace, with `/`, unless the resource's `scope` is `external`.
- Commit and blob ids are 40-hex SHA-1 (git object ids).

The **Contract** column: **C** = other tools may read it, and its meaning is stable (a change is a schema version and a changelog entry); **I** = internal.

### `session` — one agent session (C)

One row per agent session that a hook has seen. A subagent (Claude Code `agent_id`) has its own row.

| Column | Type | C/I | Meaning |
|---|---|---|---|
| `id` | TEXT PK | C | The harness's `session_id`; for a subagent `<session_id>/<agent_id>`. A generic session's `session` with `%` and `/` escaped (`%25`, `%2F`; [hooks.md](hooks.md) §12). |
| `parent_id` | TEXT | C | For a subagent: its parent session's id. |
| `agent_kind` | TEXT NOT NULL, default `'claude-code'` | C | `claude-code`, `codex` or `generic` (a host's normalised events, [hooks.md](hooks.md) §12). |
| `agent_type` | TEXT | C | The subagent type, as the harness sends it. |
| `label` | TEXT | C | `$MASCC_AGENT` of the hook process, or NULL. |
| `workspace_id` | TEXT | C | → `workspace.id`: the workspace the session works in (v14, §7). |
| `branch` | TEXT | C | Its branch when first seen (NULL if detached). |
| `base_commit` | TEXT | C | `HEAD` when first seen. |
| `started_at`, `ended_at`, `last_seen_at` | INTEGER | C | First event, `SessionEnd` (or mascc ended it for a newer session of its work, below), latest event. |
| `end_reason` | TEXT | C | The `reason` of `SessionEnd`; `reattached`: a re-attach of its task ended it (§7.4); `superseded`: a newer session of its attached work did. Such a session is live again (`ended_at` NULL) at its next event. |
| `model` | TEXT | C | The model the harness reported (v5). |
| `harness` | TEXT | C | A generic session's harness as its host named it (`Cursor`), the latest one sent ([hooks.md](hooks.md) §12); else NULL (v16). |

### `txn` — one transaction (a "work") (C)

A workspace's unit of work, from its first tool call to its landing or abort. At most one row per (`workspace_id`, `branch`) has `status` `open` or `validating`.

| Column | Type | C/I | Meaning |
|---|---|---|---|
| `id` | INTEGER PK | C | The transaction number shown as `txn #<id>` everywhere. |
| `workspace_id` | TEXT | C | → `workspace.id`: its workspace (v14, §7). |
| `branch` | TEXT | C | Its branch in the workspace. |
| `base_commit` | TEXT | C | The workspace's `HEAD` at the first call. The snapshot is `merge-base(target, base_commit)`; a sync moves it (`txn_event` `refresh`). |
| `status` | TEXT NOT NULL, default `'open'` | C | `open`, `committed` (landed), `aborted`. `validating` is declared and read (as open) but no code writes it today. "Prepared" is not a status: it is the latest of the `prepare` / `unprepare` events. Nor is "expired" (§5.2): an expired transaction is `open`. |
| `began_at`, `ended_at` | INTEGER | C | `ended_at` is set when the status becomes `committed` or `aborted`. |
| `policy` | TEXT NOT NULL, default `'branch'` | I | The boundary policy that started it (v2). |
| `task_key` | TEXT | C | The orchestrator's task (`$MASCC_TASK`), shared by the transactions of the task's retries (v6). |
| `host`, `host_id` | TEXT, INTEGER | C | Its global id `<host>:<host_id>` (v17, §9): the host whose log recorded it and its id there. A work of this store's host: the store's host and `id`. A work of another host: that host's values (`host_id` NULL for a moment: a work made from its host's hook entry before its work entry named its id). Unique together. |
| `current_host`, `current_hlc` | TEXT, INTEGER | C | The host that continues the work now ([distributed.md](distributed.md#a-works-current-host-built), v19): NULL is its `host`; another host's id when that host attached its task and continued it (the work keeps its global id); `''` when its current host released it (`workspace release --task`) and no host continues it yet. A store records and logs the events of a work whose current host is its own host, and of no other. `current_hlc`: the hybrid logical clock of the entry that made it current (NULL: 0), which orders two hosts' takeovers the same on every host. |
| `content` | TEXT | C | Its content policy ([distributed.md](distributed.md#7-content-policy), v18): NULL or `full`, or `metadata` (no file content of it leaves its host: no work-in-progress commit is pushed, its log entries are reduced at export). Set when it begins (the beginning process's `MASCC_SYNC_CONTENT`, or its attached workspace's `meta` `content:<workspace id>`) and only ever tightened; a work of another host: as its host's log says (`work.content` of its entries). |

Indexes: `txn_open_idx (workspace_id, branch, status)`, `txn_task_idx (task_key)`, `txn_host_idx (host, host_id)` (unique). The view `txn_workspace` (C, v14) is `txn` with its workspace's `repository`, `kind`, `machine` and `locator`.

### `txn_event` — a transaction's history (C)

| Column | Type | C/I | Meaning |
|---|---|---|---|
| `id` | INTEGER PK | C | |
| `txn_id` | INTEGER NOT NULL → `txn.id` | C | |
| `kind` | TEXT NOT NULL | C | `begin`, `refresh` (the base moved: a merge of or rebase onto the target; `detail.origin = "mascc"` when mascc synced it), `refresh_skip` (mascc considered a sync and did not), `prepare`, `unprepare`, `commit`, `abort`, `partial` (a partial landing), `adopt`, `boundary`, `ready` (a background probe's result), `auto` (a background landing), `expire` (its lease ran out; §5.2), `attach` (its attached workspace was attached again, §7.4), `hold` (its host said it waits: `mascc workspace hold`, detail `{"reason", "until"}`, §5.2 "Held"), `resume` (it works again: detail `{"explicit": true}` for `mascc workspace resume`, `{"explicit": false, "event": <hook event>}` for its next hook event). An `abort` with `reason: "idle"` is mascc's own, after `lease.abandon_attached_after` (§7.4); a `commit` with `via: "record"` is a landing its host recorded (`land --record`). |
| `ts` | INTEGER NOT NULL | C | |
| `detail_json` | TEXT | I | Depends on `kind`. |

Index: `txn_event_txn_idx (txn_id)`.

### `call` — one tool call (C)

Written by `PreToolUse`, completed by `PostToolUse` / `PostToolUseFailure` / `PermissionDenied`, or closed as `abandoned`.

| Column | Type | C/I | Meaning |
|---|---|---|---|
| `id` | INTEGER PK | C | |
| `call_key` | TEXT NOT NULL UNIQUE | I | Key that pairs Pre and Post events (from the session and `tool_use_id`). Its format is internal. |
| `tool_use_id` | TEXT | C | The harness's id for the call. |
| `session_id` | TEXT | C | → `session.id`. |
| `txn_id` | INTEGER | C | → `txn.id`. |
| `tool_name` | TEXT | C | As the harness names it (`Edit`, `Bash`, `apply_patch`, …). |
| `status` | TEXT NOT NULL, default `'pending'` | C | `pending` (no Post yet), `ok`, `failed`, `denied`, `abandoned` (no Post came and its batch or turn ended). |
| `workspace_id` | TEXT | C | → `workspace.id`: the workspace the call ran in (v14). Index `call_workspace_idx`. |
| `branch`, `head_commit`, `cwd` | TEXT | C | Its branch and `HEAD` then, and the directory it ran in. |
| `ts_pre`, `ts_post` | INTEGER | C | Times of the Pre and Post events. |
| `duration_ms` | INTEGER | C | The harness's `duration_ms` if sent, else `ts_post - ts_pre`. |
| `input_json` | TEXT | C | The tool input, as JSON, possibly truncated. |
| `pre_state_json` | TEXT | I | State saved at Pre for use at Post. |
| `error` | TEXT | C | The failure, for `failed` / `denied`. |
| `prompt_id` | TEXT | C | Groups the calls of one user turn (Codex: `turn_id`) (v2). |

Indexes: `call_session_idx (session_id)`, `call_ts_idx (ts_pre)`, `call_txn_idx (txn_id)`, `call_prompt_idx (prompt_id)`.

### `resource` — a thing that can be read or written (C)

| Column | Type | C/I | Meaning |
|---|---|---|---|
| `id` | INTEGER PK | C | |
| `kind` | TEXT NOT NULL | C | `file`, `symbol`, `predicate` (a search). |
| `scope` | TEXT NOT NULL, default `'repo'` | C | `repo` (path relative to the workspace, comparable across workspaces) or `external` (absolute path outside the repository). |
| `path` | TEXT NOT NULL, default `''` | C | `''` for a predicate. |
| `symbol` | TEXT NOT NULL, default `''` | C | For `kind = 'symbol'`: its qualified name. |
| `facet` | TEXT NOT NULL, default `''` | C | `''`, `whole`, `signature` or `body`. |
| `predicate` | TEXT NOT NULL, default `''` | I | Canonical JSON (sorted keys) of a Grep/Glob's arguments. |

`UNIQUE (kind, scope, path, symbol, facet, predicate)`: one row per resource.

### `access` — one read or write of a resource by a call (C)

| Column | Type | C/I | Meaning |
|---|---|---|---|
| `id` | INTEGER PK | C | |
| `call_id` | INTEGER NOT NULL → `call.id` | C | |
| `resource_id` | INTEGER → `resource.id` | C | NULL for `exec`. |
| `mode` | TEXT NOT NULL | C | `read`, `write`, `predicate` (a search ran), `exec` (a shell command whose effects mascc can't see), `peek` (a read of another work's unlanded version: the SDK's `read`, a Read inside its workspace, or a warning that showed it; not a read of this workspace's copy; a look with `mascc diff --uncommitted` has no access). |
| `workspace_id` | TEXT | C | → `workspace.id`: the workspace whose copy was touched (may be another workspace's: `isolation_violation`; v14). |
| `line_start`, `line_end` | INTEGER | C | 1-based inclusive lines, in the version the agent saw (read) or produced (write). NULL: the whole file or unknown. |
| `old_start`, `old_end` | INTEGER | C | For a write: the replaced lines in `version_before`. |
| `version_before`, `version_after` | TEXT | C | Git blob ids of the file before and after the call (`git hash-object`). |
| `detail_json` | TEXT | I | |

Indexes: `access_call_idx (call_id)`, `access_res_idx (resource_id)`, `access_mode_idx (resource_id, mode)`.

### `notification` — a warning queued for a session (C)

| Column | Type | C/I | Meaning |
|---|---|---|---|
| `id` | INTEGER PK | C | |
| `recipient_session`, `recipient_txn` | TEXT NOT NULL, INTEGER | C | Who will be warned. A warning is for the work (`recipient_txn`); `recipient_session` is the session its hook delivers it to: one row per live top-level session of the work, and a session's undelivered rows move to the work's next session when it is no longer live ([hooks.md](hooks.md) "The feed and the hook"). |
| `source_session`, `source_txn`, `source_call` | TEXT, INTEGER, INTEGER | C | What caused it. |
| `kind` | TEXT NOT NULL | C | A finding id ([findings.md](findings.md)) or a notice: `checkpoint`, `landing`, `refresh`, `subscription`, `branch` (news of another branch, §8), `duplicate` (two open works wrote the same new code, [findings.md](findings.md)). |
| `severity` | TEXT NOT NULL | C | `high`, `medium`, `low`, `info`. |
| `path` | TEXT | C | Workspace-relative path, if any. |
| `message` | TEXT NOT NULL | C | The text delivered (one item of the warning). |
| `detail_json` | TEXT | C when it holds a finding (it has `kind`): the finding's JSON ([finding.json](schemas/finding.json)); else I | |
| `dedupe_key` | TEXT NOT NULL UNIQUE | I | A second notification with the same key is not queued. One exception: an `isolation_violation` `cross_workspace` warning (key per recipient transaction, other workspace, that workspace's open work and recipient) is updated in place, while undelivered, by a later access to another file there (`severity`, `path`, `message`, `detail_json`; `created_at` and `created_rev` stay, so the event stream has one `warned` event for it); after its delivery, what it did not tell is a new row with the key `<key>#<n>` (n: the rows of that key before it), [findings.md](findings.md). |
| `coalesce_key` | TEXT | I | Undelivered notifications with the same key are merged. |
| `created_at` | INTEGER NOT NULL | C | |
| `delivered_at`, `delivered_call` | INTEGER | C | When, and in which call, the hook delivered it. NULL: not delivered yet. A notification is delivered at most once. |
| `hook_ms` | INTEGER | C | How long the delivering hook ran, from its process start (v8). More than the harness's timeout means the agent probably did not get it. |

What a delivery gave the agent is recorded with its warnings, in `detail_json.delivered` (C, also for notices): `chars` and `tokens`, the size of the warning's lines as the hook printed them (its sentence, its envelope, its hunks); on the first warning of each delivery also `deliveryChars` and `deliveryTokens`, the size of the whole warnings text (the header, every warning, the "…and N more" and budget lines). Tokens are counted as for `signals.budget` (one per four UTF-16 code units, rounded up). A warning shown by the hook of a clone on another machine has the sizes that hook reported (spec/grpc.md, "Delivery of warnings"). A warning marked delivered without being shown (superseded, private) has none.

Indexes: `notification_pending_idx (recipient_session, delivered_at)`, `notification_coalesce_idx (coalesce_key, delivered_at)`, `notification_delivered_rev_idx (delivered_rev)` (v17).

### `peek`, `peek_dep` — uncommitted reads (C)

`peek` (v9): what an agent saw of another transaction's unlanded changes. The text is kept because it is in no git object. A row of source `command` is a look and nothing more (the `peeked` event): no access (`access_id` NULL), no `peek_dep`, no reader notice when the other transaction is aborted or expires. The other sources are dirty reads.

| Column | Type | C/I | Meaning |
|---|---|---|---|
| `id` | INTEGER PK | C | |
| `txn_id` | INTEGER NOT NULL → `txn.id` | C | The reader's transaction. |
| `session_id`, `call_id`, `access_id` | TEXT, INTEGER, INTEGER | C | Where the read happened. |
| `peer_txn` | INTEGER NOT NULL → `txn.id` | C | The transaction whose code was seen. |
| `path`, `symbol` | TEXT NOT NULL, TEXT | C | What was seen (`symbol` NULL: the file). |
| `version` | TEXT | C | Blob id of the peer's version. |
| `content`, `own_content` | TEXT | I | The peer's text and the reader's own text then. |
| `symbols_json` | TEXT | I | |
| `ts` | INTEGER NOT NULL | C | |
| `source` | TEXT NOT NULL, default `'command'` | C | `command` (a look with `mascc diff --uncommitted`), `read` (the SDK's `Transaction.read`, or a Read of the file inside the peer's workspace) or `warning` (a delivered warning showed the peer's code) (v10). |

Indexes: `peek_txn_idx (txn_id)`, `peek_call_idx (call_id)`.

`peek_dep`: a dependency that the reader's later write made on what it saw. Its `peek_id` is the reader's latest peek of the symbol before that write, except that a warning showing again a version the reader had already seen does not replace the peek that showed it (a read does). Looks (source `command`) are never a dependency. `UNIQUE (txn_id, peer_txn, path, symbol)`; index `peek_dep_peer_idx (peer_txn)`. Columns `id`, `txn_id`, `peer_txn`, `path`, `symbol`, `peek_id` (→ `peek.id`), `created_at` are C; `contract_json`, `warned_json`, `dropped_warned` (0/1) are I.

### `commit_rec` — one landing attempt (C)

| Column | Type | C/I | Meaning |
|---|---|---|---|
| `id` | INTEGER PK | C | |
| `txn_id` | INTEGER NOT NULL → `txn.id` | C | |
| `target` | TEXT NOT NULL | C | The integration branch. |
| `base`, `target_tip`, `candidate` | TEXT | C | The work's base, the target's commit it was validated against, the candidate merge commit. |
| `result` | TEXT NOT NULL | C | `landed`, `rejected`, `deferred`, `partial` (as `land --json`'s `result`). A dry run or background probe writes no row. |
| `reason` | TEXT | C | Why, in words. |
| `attempts` | INTEGER NOT NULL, default 1 | C | |
| `checks_json` | TEXT | I | The landing checks that ran, without their output. |
| `started_at`, `finished_at` | INTEGER | C | |
| `cause` | TEXT | C | `findings`, `conflict`, `check`, `moved`, `precondition`, `deferred`, `landed` (v6). |
| `waits_for_json` | TEXT | I | For `deferred`: what it waits for (v6). |

Index: `commit_rec_txn_idx (txn_id)`.

### `gate_check` — accumulated landing checks (I)

Commands added to the landing checks by earlier landings: `id`, `command` (TEXT NOT NULL), `added_by_txn`, `added_at`, `active` (1/0).

### `reservation` — a starving task's reservation (I)

`id`, `task_key` (TEXT NOT NULL), `txn_id`, `paths_json` (TEXT NOT NULL: the paths reserved), `rejections` (INTEGER NOT NULL), `created_at`, `released_at` (NULL while active), `release_reason` (`transaction closed`, `grace expired`, `nothing to land`, `landed`, `released`). Index `reservation_active_idx (released_at)`.

### `workspace` — one row per workspace (C)

Every workspace a row of `txn`, `session`, `call` or `access` names has a row here (§7).

| Column | Type | C/I | Meaning |
|---|---|---|---|
| `id` | TEXT PK | C | Its id (§7): stable, unique across machines, never a path. |
| `repository` | TEXT NOT NULL | C | The repository it is a copy of: the key of the state directory (§1.1). |
| `kind` | TEXT NOT NULL | C | Its kind: `git-worktree`, `clone`, `sandbox` or `attached` in this version; an open set. |
| `machine` | TEXT NOT NULL | C | The machine (or sandbox) it is on. |
| `locator` | TEXT NOT NULL | C | Where it is, in its kind's terms. For `git-worktree`: the worktree's root, absolute. For `clone`: the clone's root on its machine, absolute. |
| `owner` | TEXT | C | The agent session it was made for, if any. |
| `branch`, `base_commit` | TEXT | C | The branch and the commit it was made from. |
| `target` | TEXT | C | The integration branch it was made for. This beats the policy's `target` for this workspace. |
| `origin` | TEXT NOT NULL | C | `mascc` (`mascc worktree new`), `claude-code` (a `WorktreeCreate` hook), `steered`, `adopted` (an existing git worktree mascc took on), `registered` (RegisterWorkspace, `workspaces.register`), `attached` (`mascc workspace attach`, §7.4), `seen` (named by a transaction, a session, a call or an access, and nothing else). |
| `name`, `task_key` | TEXT | C | |
| `created_at`, `removed_at` | INTEGER | C | `created_at` NULL for a `seen` workspace (its row bumps no revision); `removed_at` NULL while it exists. |
| `user` | TEXT | C | The user who owns it (v15, §7.2): the user of the token that registered it over TCP; NULL: the coordinator's own user. |
| `forward_seq` | INTEGER NOT NULL, default 0 | C | The highest sequence number of the events the coordinator applied from the workspace's forwarding process (v15, §7.2); 0: none. Written in the same store transaction as the event it applies. |

### `lifecycle` — session events (C)

`id`, `session_id`, `event` (TEXT NOT NULL), `ts` (INTEGER NOT NULL), `detail_json` (I). `event` is the hook event name for the lifecycle events (`SessionStart`, `SessionEnd`, `SubagentStart`, `SubagentStop`, `Stop`, `TaskCompleted`, `PostToolBatch`, `UserPromptSubmit`, `CwdChanged`, `WorktreeCreate`, `WorktreeRemove`), or one of mascc's own: `SharedCheckout`, `SteerReminder`, `WorkspaceCleanup`, `LandOnDone`. Tool events are not here; they are `call` rows.

### `raw_payload` — captured hook payloads (I)

Written only while capture is on (`mascc debug capture on`, or `MASCC_DEBUG_CAPTURE=1`): `id`, `call_id`, `session_id`, `event` (NOT NULL), `tool_name`, `ts` (NOT NULL), `json` (NOT NULL: the payload as received). Index `raw_call_idx (call_id)`. The format of `json` is the harness's, not mascc's.

### `meta` — key/value settings (I)

`key TEXT PRIMARY KEY`, `value TEXT`. Keys in use: `host` (C: the store's host, §9, v17), `raw_capture` (`'1'` = capture on), `batches:<session id>` (`'1'` = this session's harness sends `PostToolBatch`), `attached-labels:<workspace id>` (an attached workspace's `{"agent", "title", "for", "target", "max_per_delivery", "interruptions_per_hour"}`, kept for its later attaches, §7.4; a limit null or out of range: the policy's), `signals:interrupts:<session root>` and `signals:interrupts:work:<workspace id>` (the times of the interruptions the ceiling counts in the last hour, a session's, or an attached work's when its attach set its ceiling: hooks.md §3), `content:<workspace id>` (`'metadata'`: an attach of the workspace asked for `--content metadata`, or `MASCC_SYNC_CONTENT=metadata`; its works take it when they begin; never removed by a later attach: [distributed.md](distributed.md#7-content-policy)), `content-state:<workspace id>` (the published state of an attached work under `metadata` last reported in this host's log as a `state` entry), `target` (the integration branch `mascc setup` recorded: the repository's default branch at its first setup, or `setup --target`; it comes after a workspace's own and the policy's, [policy.md](policy.md#the-integration-branch)).

### `conflict` (I, unused)

Created by version 1 (`id`, `kind`, `access_a`, `access_b`, `detected_at`, `state` default `'open'`, `detail_json`). No code writes it; migration 11 still rewrites its ids. A build MUST create it (for schema compatibility) and MAY ignore it.

### SQLite's own indexes

`UNIQUE` and `PRIMARY KEY` on TEXT columns create `sqlite_autoindex_*` indexes (on `meta`, `session`, `call`, `resource`, `notification`, `peek_dep`, `workspace`). They are part of the schema as SQLite builds it, not names a build must reproduce.

## 5. Revisions and leases (schema version 12)

Version 12 adds a store-wide **revision** counter and transaction **leases** (crates/stig/store: `sqlite.rs` `migrate`, version 12; `lease.rs`). The model is etcd's (see [grpc.md](grpc.md)): revisions order events whatever the clocks of the processes (or machines) that recorded them say, and a transaction stays open only while its session renews its lease.

### 5.1 The revision (C)

```sql
CREATE TABLE revision (
  id     INTEGER PRIMARY KEY CHECK (id = 1),
  rev    INTEGER NOT NULL,
  pinned INTEGER NOT NULL DEFAULT 0  -- 1 inside a write transaction: its events share the revision it took
);
```

- `revision.rev` is the store's current revision. It never goes backwards and is never reused.
- **One revision per store transaction.** A write transaction (`BEGIN IMMEDIATE`, §2) MUST first run `UPDATE revision SET rev = rev + 1, pinned = 1`, and MUST run `UPDATE revision SET pinned = 0` just before its `COMMIT`. Every event it records gets that revision. A write outside such a transaction (an autocommit statement) advances the revision by itself (the triggers below do it when `pinned = 0`). A rolled-back transaction leaves the counter as it was.
- **Every event row has a revision column next to its time column**, set by triggers in the same statement (so in the same SQLite transaction) as the time: an `INSERT` with the time set, or an `UPDATE` of the time, stores the current revision; setting the time to `NULL` clears it. `access` has no time column: its `rev` is set when it is inserted.

| Table | Time column | Revision column |
|---|---|---|
| `session` | `started_at`, `last_seen_at`, `ended_at` | `started_rev`, `last_seen_rev`, `ended_rev` |
| `txn` | `began_at`, `ended_at`, `lease_expires_at` | `began_rev`, `ended_rev`, `lease_rev` (the renewal) |
| `txn_event` | `ts` | `rev` |
| `call` | `ts_pre`, `ts_post` | `rev_pre`, `rev_post` |
| `access` | — | `rev` |
| `notification` | `created_at`, `delivered_at` | `created_rev`, `delivered_rev` |
| `peek` | `ts` | `rev` |
| `peek_dep` | `created_at` | `created_rev` |
| `commit_rec` | `started_at`, `finished_at` | `started_rev`, `finished_rev` |
| `reservation` | `created_at`, `released_at` | `created_rev`, `released_rev` |
| `workspace` | `created_at`, `removed_at` | `created_rev`, `removed_rev` |
| `lifecycle`, `raw_payload` | `ts` | `rev` |
| `conflict` | `detected_at` | `detected_rev` |
| `gate_check` | `added_at` | `added_rev` |

The triggers are named `<table>_<rev column>_insert`, `_update` and `_clear`. A build MAY set the revision columns itself instead of using triggers, if the values are the same.

- **Rules that decide which of two events came first MUST compare revisions, not times.** Equal revisions mean "together" (one hook call, one SDK call), as equal times did before. Times stay for display, durations and metrics (`mascc metrics`, "12s ago", the hook's time budget, the background runner's waits, lease expiry). The comparisons that use revisions: a write and a delivered warning ("was the agent told before it wrote?", `dirty_read`, `read_version_mismatch`, the read-committed reads), a read and a landing or a sync (`stale_read` re-reads, refresh points), a peek and the agent's later reads and writes (uncommitted reads repaired), a green boundary and later writes, the boundary signals ("writes since the last boundary"), what landed since a work began (sync), two sessions' calls in one workspace (`isolation_violation` shared_workspace), a session's `Stop` and its last activity (idle), a turn end and the calls still pending, and the serializability graph of `mascc history`.
- **Migration.** Rows from before version 12 get revisions in time order; rows with equal times get the same revision (`DENSE_RANK` over the time; an `access` takes its call's `COALESCE(ts_post, ts_pre)`). `revision.rev` starts at the highest one.
- `mascc status --json` has `db.revision`; `mascc check --json` has `revision` and each finding's `asOf` (the revision the report was computed at); the SDK has `mascc.revision()` and each invalidation's `asOf`.

### 5.2 Leases (C)

```sql
ALTER TABLE txn ADD COLUMN lease_expires_at INTEGER;  -- epoch ms; NULL: no lease
-- txn.lease_rev: the revision of the last renewal (5.1)
CREATE INDEX txn_lease_idx ON txn(status, lease_expires_at);
```

- **Renewal.** Each hook event of a session in a workspace, each SDK call of a transaction (observe, read, sync, invalidations), and `mascc prepare` renew the lease of that workspace's open transaction to `now + lease.ttl` (policy key `lease.ttl`, default 30 minutes; [policy.md](policy.md)), in the same write transaction as the event. It renews only when more than a tenth of the TTL has passed since the last renewal (or the lease ran out): `UPDATE txn SET lease_expires_at = now + ttl WHERE id = ? AND status = 'open' AND (lease_expires_at IS NULL OR lease_expires_at < now + ttl - ttl / 10)`. The first event of a new transaction gives it its lease.
- **Expiry releases; it does not abort** (as in etcd, an expired lease deletes the keys attached to it, not the client's data). An open transaction whose `lease_expires_at` is earlier than now, and that is not expired yet, is expired by the first mascc process that notices: every hook call (before its own write transaction), every command that opens the store, and the SDK's calls. Expiring it, in one write transaction that checks both conditions again (two processes may notice at once):
  - a `txn_event` `expire` with detail `{ "reason": "lease_expired", "lease_expires_at": … }`;
  - its task's reservation released (`release_reason = 'lease_expired'`);
  - undelivered warnings about its changes withdrawn;
  - the agents that read its unlanded changes warned (`dirty_read`, high if their code uses what they read): ``txn #<id>, <who>, has expired: its owner stopped working on it, so it may not land. …``. Their dirty reads of it stay dirty reads (`rules.dirty_read` as for any open transaction).
  - `status` stays `open`.
- **The `expired` state.** An open transaction is expired while its last `expire` event's revision is at least its `lease_rev`: `EXISTS (SELECT 1 FROM txn_event e WHERE e.txn_id = t.id AND e.kind = 'expire' AND e.rev >= COALESCE(t.lease_rev, 0))`. `mascc status --json` (`leases[].state`), `mascc check --json` (`transactions[].lease.state`) and the SDK (`txn.lease.state`) show `active`, `expired` or `none`. `mascc contention` does not count an expired transaction as active work.
- **Write locks.** A write lock on a `deny`/`ask` path is held by an open transaction's writes (and writes in flight) made after its last `expire` event, by revision, while its holder was active within the lock's TTL (a path rule's `lease_ttl`, else `lease.ttl`) or is held (below). So an expiry releases the transaction's locks, and they are not given back when it becomes active again.
- **Afterwards.** An expired transaction stays landable: `mascc land` (and `txn.commit()`) validates it as any other. Its session's next event (or any new hook event in its workspace), an SDK call, or `mascc prepare` renews its lease and makes it active again; at the session's next call that may write, a hook tells the agent what other works changed meanwhile in the files the transaction had read or written, and nothing when they changed none ([hooks.md](hooks.md) "After a pause"). Only a session that worked in the transaction before its last `expire` (a call of it or of one of its subagents with `rev_pre` below that event's revision) is told: a session whose event merely arrives at an idle transaction (a new agent that changes directory into the main checkout, or reads a file there) renews it without being told. `mascc abort` aborts it.
- **Held.** A host knows when its agent starts waiting for a person (a question, an approval) and when it goes on; mascc only sees no events. `mascc workspace hold --task <key>` ([cli.md](cli.md#mascc-workspace)) records a `hold` event on the task's open work (`{"reason": <--reason or null>, "until": <now + --until, epoch ms, or null>}`) and renews its lease (an expired work becomes active again). The work is **held** while its last `hold`/`resume` event is a `hold` whose `until` is null or later than now. While held:
  - its lease does not expire (expiry skips it, as a prepared work), so its task's reservation stays; and its write locks stay, whatever the time since its last call (a held work counts as active for the locks' TTL);
  - an attached work is not abandoned for idleness (§7.4);
  - other agents' text names it as paused, with its host's reason, never as expired or as work that may not land: a warning's envelope ([hooks.md](hooks.md) "Warning delivery": `Their work: uncommitted; Builder ("Add a glossary") is paused: waiting on Alice.`, instead of whether it is still being worked on), a lock's refusal (`… (paused: waiting on Alice)` instead of `(last active …)`), `mascc status` (its `Working now`, and `leases[].paused`), `status --task`/`--all` (`paused`), and a host's warning objects (`other.paused`).
  
  It ends at a `resume` event: `mascc workspace resume --task <key>`, or **implicitly at the next hook event of the work's sessions that shows its agent working** (any event but `Stop`, `SubagentStop`, `SessionEnd`, `Notification` and `PermissionRequest`: the end of a turn and the events that say the agent waits come at about the time its host holds it, in either order), recorded in that event's write transaction before its renewal. A resume renews the lease, so its TTL starts again then. Or it ends when its `until` passes: no event is recorded; the normal rules apply from then (the lease, renewed at the hold, expires at the first process that notices, with an `expire` event and the expiry's warnings; idle abandonment counts from `until`). A hold of a held work replaces it (its reason and `until`). There is no cap on `--until` (a hold without it has none either): the host that holds a work owns its end.
- **Exceptions.** A prepared transaction (`mascc prepare`: its last `prepare`/`unprepare` event is `prepare`) does not expire: it keeps its locks until it lands or is aborted. Nor does a held one (above), until its hold ends. A transaction with no lease (`lease_expires_at` NULL: opened by a command, or open when the store was migrated to version 12) does not expire.

### 5.3 Seeding: a test contract

The conformance suite (crates/conformance, `Sandbox::seed` and `Sandbox::load_store` in src/lib.rs) writes to the store to stage states that only a race, or an older build, makes: advice queued between a call's two hooks, a sync check that ran before a landing's warning was queued, a starving task's reservation, a warning delivered before the very write it is judged against. This is a contract between the suite and every build, not something other tools may do (§6).

- **A seed is one store write transaction under the revision protocol of §5.1:** `BEGIN IMMEDIATE`; `UPDATE revision SET rev = rev + 1, pinned = 1`; the inserts (or updates); `UPDATE revision SET pinned = 0`; `COMMIT`. The triggers then fill every revision column of the seeded rows with that one new revision, exactly as for a write by mascc, so the rules that compare revisions see the seed in its place among mascc's own events.
- **Rows follow schema version 15** (§4, §5, §7: a row that names a workspace names its `workspace_id`, and that workspace has a row), with values in their stored text form: times in epoch milliseconds, `*_json` columns as JSON text, paths as §4 says, ids left to SQLite. The ids of seeded rows (and of mascc's) are read back with plain `SELECT`s.
- **Both builds re-read the store at every command and every hook event.** Nothing a process learned from the store is kept for a later process (a build MAY cache within one process), so the next mascc process sees a seed as if a mascc process had written it.
- **Seed only between mascc processes, with no daemon running** (`mascc serve`, [grpc.md](grpc.md), or a background runner, [daemon.md](daemon.md)): a long-running process may keep state in memory and miss a seed. The harness turns the background runner off (`MASCC_DAEMON=off`) and seeds inside a tool's run (between its PreToolUse and PostToolUse) or between hook events, never while a mascc process runs.
- **Old stores.** `Sandbox.loadStore` replaces `state.db` (and removes `-wal`, `-shm`) with a store built from a fixture: an older build's store as `sqlite3 state.db .dump` prints it, plus its `PRAGMA user_version` (crates/conformance/fixtures/store-v1.sql, store-v10.sql, store-v11.sql). The next mascc process migrates it (§3).

### 5.4 Idle and dormant works (C)

A work whose agent finished, or stopped, without landing or aborting stays open: a git worktree's work ends only when git shows it (§4 `txn`), and its host may never say so. Its recorded changes would go on warning every agent that touches the same files, days later ("is changing docs/x.md, 179 h ago"). So, for what others are told, an open work has a **liveness**, from its own activity only:

- **Last heard of**: the latest of its `began_at`, its calls (`ts_pre`, `ts_post`; for a work synced from another host, the times that host recorded), its own events (`begin`, `attach`, `prepare`, `unprepare`, `hold`, `resume`; not what mascc recorded about it: `expire`, `ready`, `refresh`, an `auto` probe), the `last_seen_at` of every session whose workspace is the work's (any hook event of an agent there, a prompt or a turn's end too), and the `until` of its last hold once it passed. The same measure as an attached work's abandonment (§7.4).
- **Active** while it was heard of within `warn.idle_after` ([policy.md](policy.md), default 2 hours; `off`: never idle).
- **Idle** after `warn.idle_after`. Warnings about its change (the tier classes `ww`, `breaks`, `uses`, `stale_read`, `phantom`, `duplicate`, `duplicate_same_file`, `other`, [policy.md](policy.md) "Tiers"; not those about its fate, an abort or an expiry, nor `landed_over` or `cannot_land`, which are about the target) are in the tier class **`idle`** (`digest` by default): delivered at the agent's next natural break, never as an interruption, at most `[low]` (`rank` `low`; host severity `awareness`). Its envelope says how long instead of whether it is worked on (`  Their work: uncommitted, idle for 3 hours.`, JSON `idleSince`, `at`). An arrival note names it as idle (`bob (workspace wt-b, branch b) changed docs/guide.md (1 line), 5 h ago, and is idle`; its `others[]` object has `idleSince`).
- **Dormant** after `warn.dormant_after` (default 24 hours; `off`: never). Nothing names it: its queued warnings are moot when they would be delivered (marked superseded `moot: dormant`, never shown; the findings feed leaves them out, and lists them as `withdrawn` once superseded), and arrival notes leave it out. Its writes stay recorded.
- **Active again** at the first activity of its own (above): from then on, what it changes warns as for any work. Warnings dropped while it was dormant are not given back: its next change is told anew.
- **Exceptions.** A held work (§5.2 "Held") is never idle or dormant while the hold holds: it is paused, and named so. A prepared work (§5.2 "Exceptions") is idle at most, never dormant: it waits to land, so what it changes is about to be on the target. A work that is not open has its own rules (landed, dropped).
- **What does not change.** The landing check ([findings.md](findings.md)) sees every open work, dormant or not: a dormant work's uncommitted changes are still real, and conflict when it (or a work over the same lines) lands. Leases (§5.2) are separate: `lease.ttl` releases an idle work's locks and reservation long before it is idle for warnings; an attached work is still aborted after `lease.abandon_attached_after` (§7.4), which tells its readers. Another host's work: its liveness is its own activity as its log brought it here; whether its host is up (`sync.host_timeout`, [distributed.md](distributed.md) §8, planned) does not make it active, so a down host's works go idle and dormant as any.
- **`mascc status`** lists idle and dormant works under `Idle` (`bob (workspace wt-b, branch b) is idle (nothing since 3 h ago): others' warnings about it say so`; `… is dormant (nothing since 2 d ago): others are not told about it until it is active again; land or abort it`), and `--json` `leases[].idle`: `{state: "idle" | "dormant", since, text}`, null when active ([schemas/status.json](schemas/status.json)). It is how people find the works to land or abort.

Why from the work's own activity, and two steps: the lease's 30 minutes already free what an idle work holds, but an agent paused for lunch, or a session waiting on its user overnight, still has changes others must reckon with when it comes back, so an idle work is still told, quietly and with its age; a day without a sign is a work nobody is coming back to, and telling others about it at every touch is noise that trains them to ignore warnings. *Test:* conformance `idle_works.rs` (the clock injected with `MASCC_NOW`).

## 6. What other tools may rely on

Contract (a change needs a new schema version, a changelog entry and, if it removes or changes the meaning of something, a major version):

- the location rules of §1.1 and the files `state.db`, `repo.json`, `policy.json`;
- `PRAGMA user_version` as the schema version, and that migrations only add;
- the tables and columns marked **C** in §4, with the meaning and the values listed (an enum MAY gain values; a reader MUST tolerate an unknown value);
- that times are epoch milliseconds and that `id`s only grow;
- that a delivered notification row is never deleted (an undelivered one may be withdrawn).

Internal (no promise): columns marked **I**, the shape of `*_json` columns (except a notification's finding detail), the tables `gate_check`, `reservation`, `raw_payload`, `meta`, `conflict`, the `candidates/` and `auto/` directories, and the format of `errors.log`.

Other tools MUST only read (§2). Writing to the store is reserved to mascc (and to the conformance suite's seeding, §5.3); the planned way for another program to change state is the SDK ([sdk.md](sdk.md)) or `mascc serve`'s service ([grpc.md](grpc.md)).

## 7. Workspaces (schema versions 14 and 15)

A transaction is the work of one **workspace** (and branch). A workspace is an isolated copy of the repository where one piece of work happens. It has a **kind**, and only its kind knows where it is and how to reach it: in this version `git-worktree`, a git worktree of the repository's checkout on this machine, `clone`, its own git clone of a shared remote (§7.1), `sandbox`, a clone inside a sandbox whose only link out is a gateway (§7.3), and `attached`, a directory another program manages (§7.4). Every workspace has a row in `workspace` (§4) and is named everywhere by its **id**.

- **`id`**: `ws-` and the first 16 hexadecimal digits of the SHA-1 of `<kind>\n<machine>\n<locator>` (mascc-stig-core `workspace::derive_id`). It is stable while the workspace stays where it is, it is the same in every process, and it carries no path.
- **`machine`**: the machine (or sandbox) the workspace is on. A process takes it from `$MASCC_MACHINE` (trimmed), and when that is unset or blank it is `local`. So the same path on two machines is two workspaces, and two transactions (crates/stig/store src/tests.rs `same_path_on_two_machines_is_two_workspaces`; crates/conformance tests/identity.rs). Changing `$MASCC_MACHINE` for a running agent is like moving it to another machine: its open work is not found again.
- **`locator`**: for `git-worktree`, the worktree's root on that machine; for `clone` and `sandbox`, the clone's root on that machine.
- **`repository`**: the key of the repository's state directory (§1.1). When migration 14 makes the rows of an older store, it takes the name of the directory the store is in.

**Finding a workspace.** A local caller may point at a workspace with any directory inside it: a hook's cwd, an SDK `begin` given a path, a command's directory. Inside a clone mascc made or registered, the clone's own config names its workspace (§7.1); otherwise the `git-worktree` kind resolves the directory to the worktree that contains it, and so to its id (mascc-stig-git `git_worktree::GitWorktree::resolve`, `RepoContext::workspace_of`). A path in another clone on this machine is mapped to that clone through `clones.json`, never by opening the clone's directory. A path in an attached directory is mapped to its workspace through the state directory's `attached/` (§7.4). This needs nothing written: the id is computed. A hook takes its workspace from `$MASCC_WORKSPACE` instead when it is set, and its repository from `$MASCC_REPO` ([hooks.md](hooks.md) §7). A gRPC handle names its workspace by id; the server finds its row, and refuses (`not-a-workspace`) an id it does not know, or a workspace on another machine that is not a clone (§7.2). A workspace's row is written when something first names it (origin `seen`, no revision), or when mascc creates, adopts or is told about it.

### 7.1 The `clone` kind

A clone is its own git clone of the repository's **shared remote** (on one machine, a bare repository; by default `<state dir>/remote.git`, which `mascc workspace new --kind clone` creates and fills with the integration branch). It shares no disk with the other workspaces as far as mascc is concerned: mascc learns about a clone only from what the clone publishes to the remote, never by reading its directory from another workspace. The clone's own processes (its hooks, the commands run in it) read and write its directory, as for any workspace.

- **Identity.** At creation (or registration) mascc writes the clone's `[mascc]` config section: `workspace` (its id), `cloneid`, `repository` (the state directory's key), `coordinator` (the main checkout, where the store's repository is checked out), `machine`, `target`. The id is `ws-` and 16 hex digits of the SHA-1 of `clone\n<machine>\n<clone id>`, the clone id a random value: it is not derived from the path. A process in the clone finds the store through `coordinator`. `clones.json` (§1.2) maps a path on this machine to a clone; a clone on another machine is never found by a path.
- **Snapshot and content: the work-in-progress ref.** The clone publishes its state as a commit of its working tree (as `git add -A` would stage it, from a copy of its index; tree only, no files of the main checkout), whose parent is its HEAD, with a message that carries what a tree can't (`Mascc-Head`, `Mascc-Branch`, `Mascc-Target`, `Mascc-Merging`, `Mascc-Rebasing`, `Mascc-Busy`, the short status after `Mascc-Status:`, the branch's reflog after `Mascc-Reflog:`), pushed (forced) to `refs/mascc/wip/<workspace id>` on the remote. The commit's author, committer and dates are fixed, so the same state is the same commit. Right after the push, the publishing process takes the state into the main checkout's repository: it fetches the ref there (same name; or only moves it, when the repository has the commit already) and fills the **read cache** with the state's meta and its changed files. A reader (the coordinator: any mascc process that analyses the repository) reads the main checkout's copy of the ref, with no network, and reads files, diffs, status, snapshot and HEAD from that commit. The read cache is `<git common dir>/mascc-cache/` of the main checkout: one file per (commit, path) read, named by the SHA-1 of `<commit>\0<path>`, holding `F` and the file's bytes, or `N` (no such file); a file the clone did not change is read at its HEAD, so it is cached once per HEAD. A reader that misses the cache asks git (one `git cat-file --batch` per process) and fills it. Entries older than a day are removed by a clone's background process when it starts. It also points the main checkout's `refs/heads/<branch>` at the published HEAD (not the target, nor a branch a checkout there has checked out): a landing finds the work's commits there. It never moves that branch backwards over commits from elsewhere: it moves it only when the branch's commit is in the published HEAD's history (a fast-forward) or is a commit the clone's own branch has been at (in the published reflog: the clone amended, rebased or reset its branch), as a compare-and-swap from the commit it read. Otherwise (someone fetched or pushed there a commit the published state lacks, such as the clone's newer commit before the clone published it) the branch is left as it is, and `errors.log` says so once per (branch commit, published HEAD), with the `git update-ref` that would take the published HEAD instead; a landing then lands the branch as it is there.
- **When it publishes.** After each event that may follow a write (PostToolUse, PostToolUseFailure, PostToolBatch, Stop, SubagentStop, SessionEnd); after the SDK records an observation; after mascc commits a checkpoint in it; and before a command run in it reads it (`check`, `land`, `prepare`, `abort`, `diff`, `status`, `contention`, `daemon`). At most once per `workspaces.publish_interval` (default 1 s; the test-only `MASCC_TEST_PUBLISH_INTERVAL_MS` overrides it). An unchanged state is not pushed again.
- **The background process.** A hook never pushes or fetches: it would wait for the network. After a write it only records a request (`<clone's git dir>/mascc-publish.request`: the time it was made) and, when none is running, starts the clone's **background process** (`mascc workspace publish --background`, in its own process group; it holds `<git dir>/mascc-background.lock` while it runs, so there is one per clone). That process pushes the state at most once per interval: the first request after a quiet interval at once, a request inside the interval when the interval ends. One push serves every request made before it started, so the writes of one interval are one push. A request is never lost: a request made while the process ends is seen by it after it lets its lock go (it then serves it), or by the hook, which then starts a new process. So a write is published within the interval plus the time of one push. The process ends when no request came for twice the interval (at least 2 s), or when the clone's directory is gone. A push that fails is logged (`errors.log`) and tried again after a pause. The end of a turn or a session (Stop, SubagentStop, SessionEnd), a checkpoint mascc commits, and the commands above publish at once and wait for it, so what follows them (a landing) reads the current state; a push of the background process and one of a command never cross (`<git dir>/mascc-publish.lock`). An interval of 0 (a test setting) publishes in the hook at every write, as before. A process that is not the mascc binary (a library caller of the Rust SDK) can't start the background process: it publishes at once when the interval is over, else at its next write. A delay of about a second costs nothing: news a few seconds old loses nothing for tasks of minutes.
- **Sync.** The clone's hook fetches the target from the remote (`refs/remotes/origin/<target>`, and the clone's own branch of that name when that is a fast-forward and not checked out), then merges it in place, keeping uncommitted changes, as `git-worktree` does. Before each tool call, when the main checkout's target has moved past the clone's copy, the hook asks the background process to fetch it (`<git dir>/mascc-fetch.request`, served at most once per interval; `<git dir>/mascc-fetch.done` records when the last fetch started), so that the agent's own `git merge <target>` there soon means the target as it is. The hook reads the clone's copy as the last fetch left it. The sync itself still fetches when the clone lacks the tip it merges (rare: the background process fetched it before). mascc's fetches into one clone take turns (`<git dir>/mascc-fetch.lock`): a sync that meets the background process's fetch waits for it, then finds the tip it brought; a fetch that loses the ref's lock to another git process (the agent's own `git fetch` or `git pull`: "cannot lock ref … is at … but expected …") is made again, with a growing pause, until the sync's deadline.
- **Land.** See [cli.md](cli.md#mascc-land): the compare-and-swap is a push with `--force-with-lease` to the remote's target branch. Once a repository has clones, git worktrees land the same way.
- **Liveness.** The store's lease, as for every workspace (§5.2). The kind adds: the clone exists while the main checkout's repository has its work-in-progress ref (taken in at each push). Removing its directory alone does not end it (its published state is still read); `mascc workspace remove` deletes the ref.

**Who acts** is the session (`session.id`) and the user who owns its workspace (`workspace.user`, §7.2): on the coordinator's machine its own user; for a workspace of another machine, the user of the token that registered it ([grpc.md](grpc.md) "Identity"). For a workspace of kind `sandbox` (§7.3) it is the user its gateway names, never what the sandbox says.

**Transaction ids are assigned by the coordinator.** `txn.id` is unique in one store, and with a coordinator across machines (§7.2) there is **one store** for every machine's workspaces: the coordinator's. A machine without the coordinator never makes a transaction id: its hook queues events with a sequence number of its workspace (which the coordinator applies once each), and the transaction they belong to is opened by the coordinator when it applies them; SDK clients get ids from the coordinator's answers. So transaction ids are unique across machines, and `txn #7` means the same work on every machine. What names a transaction outside the store does not use its id either: work-in-progress refs are named by workspace id (`refs/mascc/wip/<workspace id>`), which is unique across machines too (§7). Only stores that are not shared (each machine its own coordinator: the git-only mode, not built) would need a global name, the pair (`machine`, `txn.id`) or an id that includes the machine.

### 7.2 Workspaces on other machines (schema version 15)

One coordinator (its store and `mascc serve --listen`, [grpc.md](grpc.md) "Transport") serves the workspaces of other machines too. Such a workspace is a clone of the shared remote **joined** to the coordinator (`mascc workspace join`, [cli.md](cli.md#mascc-workspace)):

- **Its config** (`[mascc]` in the clone's `.git/config`) has `server` (the coordinator's address) instead of `coordinator` (a checkout on the same machine), with `workspace`, `cloneid`, `repository`, `machine` and `target` as in §7.1. Its id is `ws-` and 16 hex digits of the SHA-1 of `clone\n<machine>\n<clone id>`, computed by the coordinator when it registers the clone. Next to it, in the clone's git directory: `mascc-token` (the bearer token, mode `0600`) and `mascc-ca.pem` (the CA the clone trusts the coordinator's certificate by), unless `MASCC_TOKEN` and `MASCC_CA` say otherwise; `MASCC_SERVER` overrides `server`.
- **In the coordinator's store** its row has its `machine`, its `locator` (its directory on its machine, for display only: never read), origin `registered`, and `user`, the user of the token that registered it. It is in `clones.json` with its machine, so its work-in-progress ref is read from the shared remote; `RepoContext.clones` and `workspaces` list only this machine's.
- **Its state on its machine** (internal): `<git dir>/mascc-remote/`: `queue/<seq>.json` (one file per event the hook recorded and the coordinator has not acknowledged), `seq` (the last sequence number given), `acked` (the highest the coordinator applied), `pre/` (a call's files before it, kept from its PreToolUse to its PostToolUse), `written` (the files the work wrote), `news.json` (the news cache), `shown` (the notifications the hook showed), `status.json` (whether the coordinator answers), `told-published` (the state last announced), `publish-now` (a session ended: publish before the next event is sent), `errors.log`, and the locks `queue.lock`, `news.lock`, `forward.lock`. `news.json` also holds the write locks and their rules (`locks`, `lockRules`) and an automatic sync judged due (`sync`).
- **In the coordinator's store**, `meta` row `sync-elsewhere:<workspace id>`: the automatic sync the coordinator judged due for such a clone (transaction, target, tip, HEAD, session), sent in its `News` until the clone's hook made it or a later judgement replaced it.
- **`workspace.forward_seq`** is the highest sequence number the coordinator applied for it: an event at or below it is a duplicate and is skipped ([grpc.md](grpc.md) "The forwarding process").

### 7.3 The `sandbox` kind

A sandbox is an isolated machine whose only link out is a gateway the operator runs (`mascc gateway`, [grpc.md](grpc.md) "Gateways"). Its workspace is a clone joined to the coordinator as in §7.2, through the gateway's socket: its git remote is `mascc::<socket>` (the remote helper) and its `server` is `unix:<socket>`. Everything in §7.1 and §7.2 holds for it. What differs:

- **Kind and id.** The coordinator registers a clone as kind `sandbox` exactly when the call comes through a gateway (a gateway's token): whatever kind the request names, and never otherwise (a request for kind `sandbox` with any other token, or on the coordinator's own socket, fails with `forbidden`). Its id is `ws-` and 16 hex digits of the SHA-1 of `sandbox\n<machine>\n<clone id>`; its `machine` is the sandbox's id, its `owner` the agent and its `user` the user the gateway's configuration names.
- **Its config** has `kind = sandbox` in `[mascc]` (none, or `clone`: a clone). Its `clones.json` entry has `"kind": "sandbox"` (no `kind`: a clone).
- **Who may work in it.** Only calls through its gateway for that sandbox: another sandbox is refused (`forbidden`, as for any workspace of another machine), and so is a call with an ordinary token, even the sandbox's own user's ([grpc.md](grpc.md) "Gateways").
- **Its trace directory** (traced access, [hooks.md](hooks.md) §11): `<git dir>/mascc-trace/`, where `mascc trace exec` run in the clone writes, and its hook reads, the traces of its shell calls.
- `mascc workspace new --kind sandbox --gateway <socket>` makes one ([cli.md](cli.md#mascc-workspace)); `mascc workspace remove <id>` on the coordinator forgets it (its work-in-progress ref is deleted from the remote; its files are its machine's).

### 7.4 The `attached` kind

A directory another program (a **host**: an orchestrator) manages, whose files are the repository at a **base** commit plus an agent's edits: a throwaway checkout the host rebuilds at each attempt, in a new directory, maybe with a `.git` of its own (no remote, its own commits), whose files the host delivers itself (so a file mascc wrote there would be delivered). mascc follows the host's **task** across attempts and directories (one open work per task), keeps everything in this repository's store, and **writes nothing in the directory**: no hooks, no refs, no files, never its `.git`. `mascc workspace attach` makes one ([cli.md](cli.md#mascc-workspace)).

- **Identity.** One workspace per task: `ws-` and 16 hex digits of the SHA-1 of `attached\n<machine>\n<task key>` (not of a path). So the id is unique only within one repository's store: the same task key in two repositories gives the same id, and the repository (`MASCC_REPO`, `--repo`) scopes it. A host MUST NOT take it as unique across repositories. Attaching the task again (the next attempt, another directory, maybe from a new base: a merge of the target, conflict markers included) is the same workspace with its `locator` moved: its open work continues (keyed by the workspace id), its recorded reads and writes stay valid (their paths are workspace-relative), and the id the host passes to the hook stays the same. A new id with the work moved would have to rewrite every row that names the old one, for nothing: what a work is about is its task. The row: origin `attached`, `owner` the `--agent`, `base_commit` the base, `target`, `name` and `task_key` the task; `removed_at` when the attachment is closed.
- **Its git.** A private git dir in the state directory (I): `attached/<id>/`, with `HEAD` (the base, detached), its own `index` (the base's tree, then the directory's stat information), `commondir` (the repository's git common dir: its objects and refs are the repository's), `mascc-attached.json` (I: the directory, task, base, target, agent, when attached), `mascc-published` (I: its last published state, below: the commit, its tree, base and target, and the name of the pack that keeps its objects, tab-separated) `mascc-unpublished` (I, empty: a tool call may have written since that state) and `mascc-publish.lock` (one publish of it at a time). mascc runs every git command of its own for the directory with `GIT_DIR` that git dir and `GIT_WORK_TREE` the directory, and finds the directory's repository as that git dir (mascc-stig-git `gitinfo::register_overlay`, in every process that resolves the repository): the directory reads as a worktree of the repository at the base. git ignores the directory's own `.git`. The base must be a commit of the repository.
- **Content.** The directory's files against the base (its HEAD; branch: none), while the directory is there. Its own processes publish its state as a work-in-progress commit (§7.1's format, parent the base), at once (no network) and in the hook itself ([hooks.md](hooks.md) §7: once per batch of tool calls, none for a batch of reads, and always at the end of a turn or session). When the directory is gone (the host parked or deleted it), that commit is the work's content: so `prepare --task` validates the work without it.
- **What mascc keeps of it lives outside what git shows the operator.** The published commit is named by `mascc-published` in the private git dir, never by a ref of the repository: it is not in the operator's `git log --all`, `for-each-ref` or GUIs, and a `push --mirror` doesn't send it. Its objects are in the repository's object store (so every reader finds them), and the ones its base lacks (`git pack-objects --revs <commit> ^<base>`) are also in a pack of their own, `objects/pack/pack-<hash>.pack` with a `.keep` file: git's `gc`, `repack` and `prune` never delete or repack a kept pack's objects, whatever their age or the prune expiry, while gc doesn't see the private git dir's `HEAD`, index or files. A state equal to the last one (same tree, base and target) is not published again; a new one replaces the pack (the earlier one is deleted). An earlier mascc published to `refs/mascc/wip/<id>` in the repository: that ref is deleted at the next publish or close, and read until then. Why a kept pack, not a ref under a hidden name or objects of the private git dir's own: every ref of the repository (any namespace) is shown by `for-each-ref` and `log --all`; and objects outside the repository's store would be invisible to the many readers that run git in the repository (a landing check's `merge-base`, `merge-tree` of the published commit) unless each named another object directory. *Test:* conformance `attached.rs` `the_published_state_is_kept_out_of_the_repository_s_refs_and_from_its_gc`.
- **Attempts.** A re-attach ends the calls the task's earlier sessions left in flight (a call killed between its `PreToolUse` and `PostToolUse`: `status` `abandoned`), so they never hold anything back, and ends those sessions (`ended_at`, `end_reason` `reattached`; one that sends an event again is live again: a host may send one session id across attempts). Each attempt may bring a new harness session id, with no `SessionEnd` for the old one: the new session's first event takes over the work's undelivered warnings queued for its ended sessions, and supersedes the work's other sessions with no call in flight (`superseded`), so what was queued for an attempt reaches the next one once ([hooks.md](hooks.md) "The feed and the hook"). A write the hook saw no pre-image of is diffed against the work's last published state, else its base ([hooks.md](hooks.md) §2, "A write with no pre-image"); a `PostToolUseFailure` with no `PreToolUse` is recorded as a call of its own. Only the directory's own files are recorded (hooks.md §7).
- **Names.** Other agents' warnings, and the store's own messages about the work (an abort, an expiry, a sync's note of its landing), name it by its agent and labels (`--title`, `--for`: `reviewer (for Alice; "Move billing")`), never by its directory, id, branch or task key (the key is its host's; the envelope's `Their work:` line leaves it out); a host gets the key as data (`other.task` of a warning object, [hooks.md](hooks.md) "The answer for a host"); the labels are kept in `meta` (`attached-labels:<id>`) and in the attachment.
- **Delivery limits.** The attach may set the work's own warnings per delivery and ceiling on interruptions (`--max-per-delivery`, `--interruptions-per-hour`, sticky, in `attached-labels:<id>`): they replace `warn.max_per_delivery` and `signals.budget` for this work only, and its ceiling counts the work's interruptions across its sessions ([cli.md](cli.md#mascc-workspace), [hooks.md](hooks.md) §3).
- **Sync.** Never: the host manages the files (the kind's sync is skipped, reason `policy`, and the hook never considers one: no advice to merge either). No automatic commits (`automation.boundaries`), no on-done or on-turn landing, no adoption, shared mode or steering at `SessionStart`.
- **Land.** Only the host lands: `mascc land` refuses it, `--all` skips it, and the host records its landing (`land --record <commit> --task <key>`) or its end (`abort --task <key>`) ([cli.md](cli.md#mascc-land)). Commits on the target that mascc was not told of (the host fast-forwards it from a remote) are landings by others, as always.
- **Liveness.** The attachment (its private git dir), not the directory: a directory that is gone does not end the work, and the lifecycle (which aborts the work of a removed workspace) leaves it open. Closing the attachment (`land --record`, `abort --task`, `workspace remove`, expiry) removes its private git dir (its published state with it) and the kept pack of that state, and sets `removed_at`; the host's later hook events in it record nothing.
- **No directory** (`attach --no-dir`). The agent works in a sandbox no process of this machine can read; its host passes its events and reports its files ([hooks.md](hooks.md) §12 "A work with no directory"). The workspace is the same kind with the same identity (one per task; a task may move between a directory and none at a re-attach); `mascc-attached.json` has `noDir: true` and its `root` is where the agent sees its checkout (`--root`, never read here) or a path of mascc's own that is never made (`attached/<id>/checkout`). Its private git dir has `HEAD` (the base) and `commondir` but no `index`, and nothing is published (no `mascc-published`, no kept pack). **Content** is the state its host last reported with a `post`: `attached/<id>/mascc-state.json` (I: `{base, coordinator, files: [{path, base, blob, hunks}], at}`), replaced at each report, removed with the attachment and at a re-attach to another base (the next attempt reports against its own base). Through it the work's changed files, their hunks against the base and their blob ids are exact; a changed file's text is read only when its blob is in the repository's objects (an error otherwise: never taken for a deleted file), and `grep` of it can't be evaluated. Another host's such work, applied from its log ([distributed.md](distributed.md)), keeps its state in `host-state/<workspace id>.json` (I), the same way.
- **Expiry: abandoned when idle.** The lease (§5.2) releases an idle attached work's locks and reservation as any work's. In addition, an open attached work that nothing was heard of for `lease.abandon_attached_after` (default 24 hours; `off`: never; [policy.md](policy.md)) is **aborted** by mascc, because its host may never say that it ended (a session closed somewhere no process sees): "heard of" is the latest of its attach, its sessions' `last_seen_at`, its calls, its `begin`, `attach`, `prepare`, `unprepare`, `hold` and `resume` events (not mascc's own `expire`), and the `until` of its last hold once it passed. A held work (§5.2 "Held": a session waiting on a person, as its host said) is never abandoned while the hold holds. The first process that notices does it (every hook event of the repository, for the other attachments; every command that opens the store, as for lease expiry), each in its own store transaction: an `abort` event with `{"explicit": false, "reason": "idle", "idle_ms", "after_ms"}`, its task's reservation released (`release_reason = 'idle'`), its undelivered warnings withdrawn and its readers warned (as `mascc abort`), and its attachment closed. An attachment with no open work is closed after the same period. Why 24 hours and on by default: the lease (30 minutes) already takes back what an idle work holds, so this only ends works whose host never said so; without it they would stay open for good, counted in every overlap and warning; a day keeps a session paused overnight alive, and a host that knows its session waits (for a person) holds its work (`workspace hold`, §5.2) rather than setting `off` or a longer period. Only this kind: another workspace's work ends when git shows it (§4 `txn`), its directory and branch being mascc's to see.

## 9. The host's event log (schema version 17)

The store's side of distributed coordination ([distributed.md](distributed.md), which is the contract of the log's
format and of applying it). (crates/stig/store `log.rs`; crates/stig/hooks `log.rs`.)

- **The store's host** is `meta.host`, fixed when the store is made or migrated to v17 (`$MASCC_MACHINE`, else
  `local`).
- **A work's global id** is `txn.host`:`txn.host_id` (§4). A row inserted without a host (by mascc on this host, or a
  test's seed) gets the store's host and its own id (the trigger `txn_host_insert`).
- **The clock**: `revision.hlc` (INTEGER NOT NULL, default 0), the store's hybrid logical clock, `(wall ms << 16) +
  counter`, set in the store transaction that records or applies an entry.
- **`event_log` (C)**, one row per entry of a host's log, this host's and those applied from others:

| Column | Type | C/I | Meaning |
|---|---|---|---|
| `host`, `seq` | TEXT NOT NULL, INTEGER NOT NULL | C | The entry: its host and its host's sequence number (1, 2, 3, … no gap). Primary key. |
| `hlc` | INTEGER NOT NULL | C | Its hybrid logical clock on its host. |
| `ts` | INTEGER NOT NULL | C | Its wall time on its host (ms). |
| `rev` | INTEGER | C | The revision of the store transaction that recorded (or applied) it: the rows its event recorded share it. Index `event_log_rev_idx`. |
| `kind` | TEXT NOT NULL | C | `hook`, `txn` or `state` ([distributed.md](distributed.md) §3; `state`: a work's files under `sync.content: metadata`, §7). |
| `work` | TEXT | C | The global id of the work it is about, when known. |
| `body_json` | TEXT NOT NULL | C | The entry's body (distributed.md §3), or the literal JSON `null` when packed. |
| `body_zlib` | BLOB | C | When present, a gzip stream containing the original UTF-8 body, up to 4 MiB uncompressed. Use `sync export` for decoded entries. |

An entry of this host is appended in the store transaction that records its event; an entry of another host is
inserted in the transaction that applies it, so it is applied once. `MAX(seq)` of a host is this host's last entry,
or the last applied of another host.

- **What is kept is what was recorded.** Under `sync.content: metadata` ([distributed.md](distributed.md) §7) the
  entries are reduced when they leave the store (an export, any transport), never in `event_log`: this host's own
  analyses need what it recorded. An entry applied from another host is kept as it came.
- **A work of another host** changes only through its host's log: `insert_txn_event` and `set_txn_status` leave it
  unchanged unless an entry of its host is being applied, the expiry of leases and the lifecycle check skip it.

## 8. Branch summaries (the outer level)

On each machine the inner level is as above (the store, worktrees, agents landing into the machine's branch, e.g. `feature/alice`). Between machines, the branches of one shared repository coordinate through the shared git remote only, and only on committed work. What one branch tells the others is its **summary**: what its commits since the merge base with the target (`main`) wrote and read. Only a **source** has one: a branch that intends to land into the target (an open pull request, its owner's `mascc branch publish`, or `branches.publish`; [cli.md](cli.md#mascc-branch) "Which branches are sources"). Every branch reads the others' summaries.

**Where.** `refs/mascc/obs/<branch>` (C): a commit whose tree has one file, `summary.json`. Each new summary is a new commit whose parent is the previous one (the remote's, when it has one); a summary that did not change makes no commit. Summary commits have author and committer `mascc <mascc@localhost>` and the branch tip's committer time as their dates, so the same summary on the same parent is the same commit. Only the branch's owner publishes it. `mascc branch private` (or a `branches.private` glob, at the next fetch) deletes it from the remote. When a summary last **moved** is its commit's date: a source whose summary has not moved for `branches.dormant_after` is dormant (no news from it). `mascc branch fetch` keeps the remote's summaries at `refs/mascc/fetched/<remote>/<branch>` (I; `<remote>` with characters other than letters, digits, `-`, `_` and `.` replaced by `_`). Refs under `refs/mascc/` are not fetched by a normal clone.

**Rebuildable.** The summary is a function of the branch's history and the store: built again from the same branch tip, target tip and store, it is the same text (the same blob). It holds no time but the commits' own. The store stays the source of truth; the ref can be deleted and published again. So a branch that becomes a source gets its full summary at once, from all its history since the merge base.

**The owner's mark** (C) is in the clone's git config, not in a ref: `branch.<branch>.masccPublish`, `true` after `mascc branch publish`, `false` after `mascc branch private`. Git config, because it is the owner's word on the owner's machine: it is shared by the clone's worktrees, git moves it with the branch (`git branch -m`) and drops it with the branch (`git branch -D`), and it is never pushed (another machine with a copy of the branch does not inherit it; the summary ref on the remote is what the others see).

**The file** (C), JSON with two-space indents and a final newline; arrays in a stable order (files and reads sorted by path, commits oldest first):

| Field | Meaning |
|---|---|
| `format` | `"mascc.branch-summary/1"`. A reader ignores a summary of another format. |
| `branch`, `target` | The branch, and the branch it lands into (`branches.target`, else `main` or `master`). |
| `tip`, `mergeBase` | The branch's commit, and its merge base with the target (as the remote had the target when it was built). |
| `author` | `{name, email}` of the newest commit that is not a merge (a landing's merge commit is mascc's). |
| `commits[]` | The commits `mergeBase..tip`, oldest first: `{commit, author, email, subject, time` (committer time, seconds)`, merge` (it has two parents)`, txn}`. `txn`: the transaction mascc landed it in (from `commit_rec`: the commits between a landing's `target_tip` and its `candidate`, for landings into this branch); null: a commit mascc did not record (plain git, or another machine). |
| `readsKnown` | `all` (every commit was recorded, or there are none), `some`, `none`: whether `reads` can be complete. |
| `writes[]` | One per file changed between `mergeBase` and `tip`, from the diff: `{path, status` (`added`, `modified`, `deleted`)`, old, new` (the changed line ranges, `[start, end]`, 1-based, in the merge base's and the tip's version; a pure insertion is `[p, p-1]`: before line p)`, symbols, removedNames, uses, commits, source}`. `symbols[]`: for a file a parser reads (Python, TypeScript, JavaScript), the definitions the change touches, `{qualname, name, change, before, after}` with `change` `signature` (its signature text changed: `before` and `after` are the texts), `removed` (gone or renamed), `added`, or `body`. `removedNames[]`: for other text files, the headings and keys it removes or renames ([findings.md](findings.md), names). `uses[]`: the names its new lines use (at most 200). `commits[]`: the commits that touched it, newest first. `source`: `store` when mascc recorded every one of them, else `diff`. |
| `reads[]` | The file reads of the transactions in `commits[].txn` (from `access`, mode `read`): `{path, lines` (`[start, end]`, null: the whole file)`, version` (the blob read)`, txn}`. Nothing of uncommitted work: a transaction appears only once it landed into the branch. |

**What reads them.** `mascc branch fetch` compares the other branches' summaries with this machine's branches and open works and queues warnings of kind `branch` (`notification.kind`, with `detail_json` holding `branch`, `author`, `tip`, `commit`, `state` (`committed` or `landed`), `target` and the warning's `envelope`, made when it is queued); `mascc branch check` names, by their summaries, the branches that landed on the target since a branch's merge base.
