# Gaps

mascc (Multi-agent System Concurrency and Coordination) is a suite of concurrency and coordination tools for multi-agent
systems: stig, coordination through the shared work, and the board, coordination through communication. This page lists
the open gaps in stig's specified surface:

- **Unobservable**: what the black-box conformance suite (crates/conformance) cannot see or control.
- **Inconsistent**: where the `mascc` binary disagrees with this spec, with itself or with its docs.

Each entry says what is true today and the contract. "Contract: as today" means the behaviour is the contract and the
entry only records why it is odd. Where an entry and another spec file disagree, the entry says which one is right.

## Unobservable

### Why a landing passed
`land --json` lists the blocking findings; `belowThreshold` is only a count, and the findings at `"warn"` are not
listed. Whether a change counted as a return-value change (a tuple: yes; a dict: no) is not visible.
Contract: each land result gets `findings` (every finding, with its `level`), as `prepare --json` has, next to
`blocking`.

### State outside git
The local policy (`policy.json` in the state directory) and the store are not in git. A trace records the local policy
file but not the store, so a replay starts from an empty store, as the recording did.
Contract: as today; a trace may start from a store snapshot only after the store schema is frozen
([store.md](store.md)).

### `mascc hook --help`
`mascc hook --help` prints nothing and exits 0 (it reads stdin as an event). The hook's option `--agent` is listed only
in the docs ([cli.md](cli.md) lists it under "Accepted but not in --help").
Contract: `mascc hook --help` prints a usage that names `--agent`, exit 0.

### Commands whose help does not mention `-h`
`setup`, `uninstall`, `diff`, `workspace` and `worktree` accept `-h`/`--help`, but their help text does not mention it
([cli.md](cli.md) lists them under "Accepted but not in --help"). Harmless; listed so the check stays exact.

### Store revisions
"One store transaction, one revision" and "a rollback leaves the counter" are unit tests
(crates/stig/store/src/tests.rs): no public surface makes one event write in two store transactions, or roll one back.
Contract: as today.

### Old stores
The conformance suite upgrades committed fixture stores of schema versions 1, 10 and 11
(crates/conformance/fixtures/store-v*.sql) and checks the result with SQL. There is no fixture for the other old
versions, and the upgraded store is not checked through `log`, `check` or `history`.
Contract: a fixture per old schema version; a test checks what `log`, `check` and `history` show after the upgrade.

## Inconsistent

### CLI exit codes

| Case | Today | Contract |
|---|---|---|
| An invalid policy | `policy` and `diff` 1; `land`, `prepare`, `check`, `test-status`, `worktree new`, `workspace new` 2; `branch`, `workspace` list and prune, and `worktree adopt` use the defaults; the hook uses the defaults and logs | 2 for every command; the hook keeps its fallback |
| A repository where mascc is not enabled | `status` and `policy` 0; commands with a yes/no answer (`check`, `land`, `prepare`, `abort`) 2; others 1 | as today |
| An internal error in `check` or `prepare`: 2; elsewhere 1 | — | as today |

### JSON keeps the word "refresh"
`check --json` has `refreshes`, `refreshesByMascc` and lifecycle `change: "refreshed"`; `metrics --json` has
`refreshes`; the notification kind is `refresh`, and the store's transaction events are `refresh` and `refresh_skip`.
Everywhere else the operation is called sync.
Contract: as today (the names are in the schemas); a rename is a schema change with a changelog entry.

### JSON output shapes
- **Field casing is mixed.** `status`, `log`, `sessions`, `contention`, `debug` and rows taken from the store use
  snake_case; `check`, `land`, `prepare`, `abort`, `metrics`, `history`, `diff` and `workspace` use camelCase.
  Contract: the names in the schemas, as they are; no third style.
- **`peek` in stored values**: an access's `mode: "peek"` (`log --json`, the store) and `history`'s `restsOn: "peek"`,
  `peekSource`. Contract: as today; a rename to `uncommitted` is a schema change.
- **`contention --json` reuses words**: `findings[].kind` is `ww`/`rw` (access pairs, not finding rules) and
  `severity` is an integer score. Contract: as today, said in the schema.
- **`diff --json` `changedAt` can be a fraction** (a file's mtime). Every other time is integer milliseconds.
  Contract: integer milliseconds.
- **The harness has two names in `status --json`**: `working[].sessions[].agent` is a display name ("Claude Code");
  elsewhere it is the kind (`claude-code`). Contract: add `agent_kind`.
- **Options that don't change the JSON**: `status --verbose` and `diff --stat`/`--name-only` are ignored with `--json`;
  `history --compare` changes the root from an object to an array; `worktree adopt --json` prints `null` when there is
  nothing to do, and `worktree adopt` and `workspace remove` print one line where the others print indented JSON.
  Contract: as today (in the schemas).
- **`status --json` `waiting[].findings` is text**, one line per finding, not finding objects. Contract: finding
  objects.
- **Calls without a session**: `history --compare` can show a `session:-` group of calls with no session, apparently
  the reads recorded by `mascc diff --uncommitted`. Not investigated further.

### `policy show --json` is not a policy file
It prints the resolved internal form (`lease.ttl_ms`, `rules.<id>` as `{level, options, source}`, `source`), which
does not validate against `policy.json`.
Contract: it gets its own schema (`schemas/policy-effective.json`) before other tools use it; until then it is not
contract.

### Findings
- **`level` is optional on a finding**: it is set only when a policy was read. Contract: always present on a printed
  finding.
- **`asOf`**: `check --json` findings have `asOf`, the store revision they were computed at ([store.md](store.md)
  §5.1); `land --json` and `prepare --json` findings do not, and [findings.md](findings.md) says a finding has no
  `asOf`. Contract: every printed finding has it.
- **`rules.opaque: "error"` is accepted but does nothing**: `opaque` (severity `info`) never blocks. Contract: the
  policy rejects `"error"` for `opaque`, or the docs say it has no effect.
- **`isolation_violation`** defaults to `"error"` with `min_severity: "high"`, but a `shared_workspace` finding and a
  cross-workspace read are `medium`, so by default they never block. Contract: as today, said in
  [findings.md](findings.md); whether it is intended is not decided.

### Hooks
- **A `PostToolUseFailure` answer says `hookEventName: "PostToolUse"`.** Contract: echo the event received.
- **The 1,800-character limit covers only the warnings block**; other notes are appended after it, so
  `additionalContext` has no hard limit. Contract: a hard limit on the whole text ([hooks.md](hooks.md)).
- **`errors.log` outside a repository goes to `$HOME/.mascc/errors.log`**, ignoring `MASCC_HOME`. Contract:
  `$MASCC_HOME/errors.log`.
- **A cut string can keep half a surrogate pair.** A lone UTF-16 surrogate in a payload is read as U+FFFD, but a long
  string that the hook shortens before storing it as JSON (`call.input_json`) can be cut inside a pair and keep a
  `\uXXXX` escape of one half. Contract: U+FFFD everywhere.
- **Arrival notes are approximate and hook-only** ([hooks.md](hooks.md) "Arrival notes"). The lines a work changed
  in a file are the union of its recorded writes' ranges, each in the coordinates of the file as that write left
  it, so a file edited in several places over time can be counted a few lines off; "is changing" means it wrote
  there, not that its copy still differs (a change undone is still named). The SDKs and a clone joined to a
  coordinator on another machine get none (that clone's hook shows the coordinator's queue from its cache, so a
  note would come only at a break), and none at session start (no harness names the instructions' paths there).
  Cost, measured with 50 other open works (30 of 60 directories busy) on a machine at load average 50–80: an
  attached work's `PostToolUse` + `PostToolBatch` at its first read in each directory, p95 39–86 ms with notes,
  53–98 ms without (within the noise; the budget is 150 ms). Contract: the same notes everywhere a work reads.
- **`MASCC_ANSWER=full` in a clone joined to a coordinator on another machine** gives `"mascc": {"warnings": []}`:
  the clone's hook shows warnings from the cache its forwarding process keeps, as text, and the cache has no data
  for them. Contract: the same warning objects as on the coordinator ([hooks.md](hooks.md) "The answer for a host").

- **The findings feed sees a target move only through mascc** (`mascc findings`, [cli.md](cli.md#mascc-findings)).
  A landing by `mascc land` or recorded by `mascc land --record` queues the other open works the landing check's
  findings at once; a commit pushed to the target any other way queues nothing until a work's next hook, `check` or
  `prepare`, so its feed shows nothing before then. Contract: a moved target is checked against the open works
  whatever moved it.
- **What the hook works out at delivery is not in the feed until a hook runs.** The notices about code built on a
  peer's uncommitted symbol that changed again (`dirty_read` from a peek) are queued by the work's own hook, at its
  delivery; a warning rewritten in place without being queued again (a merged notice about reads of another
  workspace, a sync's promise that it could not keep) keeps its position, so `--since` does not list it again.
  Contract: both are in the feed when they arise.
- **A target change with no landed work behind it is `awareness` in the feed** (and in the hook's answer): a
  `stale_read` about the target's commits has `other` null, so the host severity table cannot say the other work
  landed. Contract: the landed work found from the commit (`other.state` `landed`).

### A peer's second change is noticed only in a hook call that parses code
An agent whose code uses a symbol it saw in a peer's unlanded work (with `diff --uncommitted`, or in a warning) is
warned when the peer changes that symbol again ("changed area again since mascc showed it to you"). The SDK looks for
that at every delivery; the hook only in a call that loaded a parser, so a call that touches no code file (a read of
the README, a shell command) delivers nothing and the warning waits for a later call. The peer's abort is not affected.
Contract: every delivery checks, as the SDK does.

### Store
- **`meta.target` is read in several places but nothing writes it.** Contract: dropped; the target comes from the
  workspace record or `--target`.
- **`txn.status = 'validating'` is declared and read but never set.** Contract: `open`, `committed`, `aborted`;
  `validating` is reserved.
- **The `conflict` table is never written** (a migration still updates it). Contract: a build creates it and may
  ignore it.
- **`repo.json` records the resolved path of the git common directory, while the directory key hashes its realpath.**
  Contract: record the realpath.
- **Foreign keys are enforced** (`PRAGMA foreign_keys = ON` when the store opens), though [store.md](store.md) says
  they are not. Contract: [store.md](store.md)'s: readers must not assume a referenced row exists.

### Distributed coordination (the log, [distributed.md](distributed.md))
- **Rules order events across hosts by this store's revisions, not by their HLC.** An applied event takes the revision
  of the transaction that applies it, so "told before wrote" and "read before change" between two hosts follow the
  order this store learnt them. Contract: they compare HLCs (distributed.md §2), with the git sync.
- **A delivery after the hook's store transaction is not logged as delivered** (the warnings a sync step or a boundary
  step delivers): another host keeps them undelivered. Contract: every delivery is in its host's log.
- **A delivered warning's sizes (`detail_json.delivered`) are not logged**, and a warning is matched on another host
  by its session, kind, path and the two works (the first undelivered match). Contract: the same, with sizes.
- **An SDK's observations are not logged** (`Transaction.observe`, its `read`, and the gRPC calls behind them): their
  works' events are (`txn` entries), their sessions, calls and accesses are not. Contract: logged as entries another
  host applies as their store records them.
- **Hook events outside a workspace are not logged** (an event `MASCC_REPO` names no workspace for; such events record
  little: a session's lifecycle). Contract: logged, applied as the session's.
- **A command on another host's work changes nothing and says nothing** (`abort --txn` of a work of another host):
  the store leaves it as it is. Contract: the command says the work is another host's.
- **The log is never compacted**: `event_log` grows with every event (a payload's long `tool_response` strings cut to
  2048 bytes). Contract: compaction to a snapshot (distributed.md §8).
- **Only attached works' content travels** (`refs/mascc/wip/<id>` is pushed for open works in attached workspaces): a
  work in a `git-worktree` or `clone` workspace of another host has no content there, so warnings name its lines but
  don't quote them, and symbols are judged from the accesses alone. Contract: every kind's work in progress is pushed
  (distributed.md §1.3).
- **The `git` transport uses git's own credentials, not the repository's local configuration** (the sync runs git in
  the store's object database, not in the repository). Contract: the repository's remote and credentials.
- **`sync.namespace` does not exist**: the refs are always under `refs/mascc/`. Contract: distributed.md §8.
- **A hook run by `mascc serve` does not push at the end of a turn** (only a hook process does); the daemon pushes
  within an interval. Contract: every turn end pushes when the repository syncs.

### Policy
- **A duration must fit in a safe integer**: the build checks it, but neither the schema nor [policy.md](policy.md)
  says so. Contract: in [policy.md](policy.md) prose.

### Testing by hand
When a shell has `MASCC_TASK` set (an orchestrated session), a hand-run sandbox records it on its transactions. The
conformance harness clears the `MASCC_*` variables; hand-run checks must too.
