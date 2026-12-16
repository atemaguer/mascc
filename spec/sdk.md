# The SDK

This contract covers the stig SDK. An application reports what its agents read, write and search in Git workspaces. It receives invalidations, findings and landing results as data. The [board contract](board.md) covers the separate clients for tasks and messages. The hooks and the CLI commands `check`, `prepare`, `abort` and `land` work on the same store with the same code. Reference: the Rust crate `mascc-stig-sdk` (`crates/stig/sdk`: `lib.rs`, the API; `types.rs`, the types; `local.rs`, the in-process implementation; `backend.rs`, the `Backend` trait a daemon client implements). User guide: [docs/sdk.md](../docs/sdk.md).

The same operations, with the same meaning, are offered by `mascc serve`'s gRPC service ([grpc.md](grpc.md)), which is built on this API. This file is the contract for those operations. Names are given in camelCase, as the JSON forms of the types use them; the Rust names are listed in [Rust names](#rust-names).

Words: a **transaction** is the work of one workspace from its first observation until it lands (commit), or is aborted. "The target" is the integration branch.

## Exports

| Export (Rust) | Kind |
|---|---|
| `open(repo_dir, OpenOptions)` | function → `Result<Mascc>` |
| `Mascc::with_backend(backend, poll_ms)` | a `Mascc` over another `Backend` (a client of `mascc serve`) |
| `Error` | enum: `Mascc(MasccError { code, message })`, `Policy(PolicyError)`, `Internal(String)`; `Error::code() → Option<ErrorCode>` |
| `ErrorCode` | the nine codes below; `as_str()` gives the string |
| `PolicyError` | an invalid policy; the message names the file and key, as the CLI does |
| `Backend`, `TxnHandle`, `ObserveOutcome` | the backend trait |
| `format_warnings`, `public_finding` | `Mascc::format` as a function; a stored finding without `callIds` |
| types | `OpenOptions`, `BeginOptions`, `ValidateOptions`, `LandOptions`, `PrepareOptions`, `AbortOptions`, `ReadOptions`, `Observation` (`ReadObservation`, `WriteObservation`, `SearchObservation`), `Warning`, `Warnings`, `Source`, `InvalidatedRead`, `Lease`, `LeaseState`, `UncommittedRead`, `PeerVersion`, `PeerWork`, `Green`, `SyncResult`, `SyncSkipReason`, `LandedWork`, `AdaptItem`, `AdaptNow`, `AdaptSite`, `AdaptCaller`, `Finding`, `FindingOther`, `Caller`, `LandResult`, `LandOutcome`, `CheckRun`, `Held`, `ReadVersion`, `PreparedInfo`, `PrepareResult`, `AbortResult`, `Lines`, `ListenerId` |

`Lines` is `[start, end]` (`(i64, i64)` in Rust): 1-based, both ends included. Every result type serializes with serde to the JSON below (camelCase keys; optional fields absent rather than null where the TypeScript SDK left them out), and deserializes from it.

## `open(repoDir, options?) → Mascc`

Opens mascc for the git repository that contains `repoDir`: the store, the policy and the parsers.

| Option | Type | Default | Meaning |
|---|---|---|---|
| `policy` | `PolicyInput` | none | A policy object, put on top of the policy files (or used alone with `policyFiles: false`). Same keys and rules as the policy file ([policy.md](policy.md)); `version` may be left out. It is validated at once. |
| `policyFiles` | boolean | `true` | Read `.mascc/policy.json` and the local policy. |
| `create` | boolean | `true` | Enable mascc for the repository if it is not enabled yet (what `mascc setup --no-hooks` does). |
| `pollMs` | number | `500` | How often `on('invalidate')` looks for new invalidations, in ms. |
| `server` | string | `MASCC_SERVER`, else the one a joined clone names | A coordinator on another machine, `<host>:<port>`, reached over TCP with TLS ([grpc.md](grpc.md) "Transport"). With one, every call goes there: the store of this machine is not opened (`create` does nothing), and no server is ever started. `begin(<path>)` then names a clone of this machine joined to it (`mascc workspace join`), which publishes its state before an observation, `validate`, `prepare` and `commit` (the Rust SDK with mascc-stig-git; Python and TypeScript with the `Publish` call, [grpc.md](grpc.md) "Publishing without the mascc binary": that machine needs git, not the mascc binary). |
| `token` | string | `MASCC_TOKEN`, else the joined clone's | The bearer token sent with every call to `server`. |
| `ca` | path | `MASCC_CA`, else the joined clone's | The certificate (PEM) the server's certificate must be signed by; none: the usual roots. |

In Rust these are the fields of `OpenOptions` (`policy: Option<serde_json::Value>`, `policy_files`, `create`, `poll_ms`, `server`, `token`, `ca`); `OpenOptions::default()` has the defaults. Over TCP two more error codes can come: `unauthenticated` (no token, or one the server does not accept) and `forbidden` (another user's workspace); the Rust SDK reports them as internal errors that name the code.

Errors: `MasccError` `not-a-repository` (no git repository at `repoDir`); `not-enabled` (not enabled and `create: false`); `PolicyError` (an invalid `policy` object).

## `Mascc`

| Member | Result | Meaning |
|---|---|---|
| `begin({ workspace, agent?, task?, session?, owner? })` | `Transaction` | Starts, or continues, the transaction of one workspace. Writes nothing to the store until the first observation, but the workspace's own row when it has none ([store.md](store.md) §7). `workspace`: a `Workspace`, a workspace id (a string of the form `ws-` and 16 hexadecimal digits), or a path: any other string (or a path object), a directory inside a workspace of kind `git-worktree` or inside a clone (kind `clone`) on this machine, which its kind resolves. `agent`: the name other agents' warnings use. `task`: the task id; a task keeps its identity and landing priority across retries. `session`: default is one session per workspace (`sha1("sdk:" + locator)`, first 16 hex digits). `owner`: the person this session works for, as the harness names them (local mode; ignored over TCP, where a token's user is the user): sessions of one owner in one workspace are one party (the hook's `MASCC_OWNER`, [hooks.md](hooks.md)), the owner names the session when `agent` is not given, and a workspace with no user yet gets it as its user (warnings to other users' agents say `user <owner>`). The policy's `automation.owners.<owner>` settings apply to the work of a workspace whose user it is ([policy.md](policy.md)): for example, the owner's work lands at each turn end and others' by the harness. Errors: `closed`; `not-a-workspace` (a path not in a workspace of this repository, after the workspace list is read again once; an id the store doesn't know). |
| `workspaces.register(kind, locator, owner?)` | `Workspace` | Tells mascc about a workspace a harness made itself, and gives it with its id. In this version `git-worktree` (`locator`: a directory inside the worktree) and `clone` (`locator`: the clone's directory on this machine; its `origin` must be the repository's shared remote, [store.md](store.md) §7.1); another kind: `unsupported`. Errors: `closed`; `unsupported`; `not-a-workspace` (the locator names no workspace of the kind in this repository, or a clone of another remote). Rust: `workspaces().register(kind, locator)`, `register_for(kind, locator, owner)`. |
| `workspaces.list()` | `Workspace[]` | The workspaces mascc knows and has not removed, by id. Errors: `closed`. |
| `on('invalidate', fn(w: Warning, txn: Transaction))` | `this` | Push instead of poll. While at least one listener exists, mascc polls every `pollMs`, and also soon after each `observe()`. Each new invalidation of a transaction begun with this `Mascc` is passed to `fn` and counts as delivered. Rust: `on_invalidate(f) → ListenerId`; `f` runs on the polling thread and gets the same `Transaction` handle `begin` returned (`==`). |
| `on('error', fn(err))` | `this` | Errors from background work (polling, an automatic sync). Without an `error` listener such an error is thrown. Rust: `on_error(f) → ListenerId`; without a listener, `observe` returns its automatic sync's error, and the polling thread writes its errors to stderr (there is no caller to throw to). |
| `off(event, fn)` | `this` | Removes a listener. With no `invalidate` listener left, polling stops. Rust: `off(id) → bool`. |
| `events({ since?, kinds?, also?, txn?, task?, owner?, workspace?, attention?, coalesceMs?, buffer?, as?, resume? })` | an async iterator of events | The repository's event stream ([grpc.md](grpc.md#events)): every event after `since` (replayed from the store, then live; from now without it: from the store's revision that `Revision` answers when the stream opens, which every subscription then names, so a connection lost before the first event loses none, [grpc.md](grpc.md#events)), in revision order, as the JSON form `mascc events --json` prints. `kinds`: only these (none: the default kinds); `also`: these too (`also: ['peeked']`: every default kind and `peeked`), the request's `also`. The iterator's `revision` is the revision of the last event it gave: subscribing again from it misses nothing and repeats nothing. A gap is given as an event `{ kind: 'gap', resumeFrom }`, and the iterator subscribes again from `resumeFrom` (also after a dropped connection) unless `resume` is false. The client stops reading the connection when 256 events wait unread, so a slow consumer gets a gap rather than unbounded memory. Errors (from the iterator): `invalid` (an unknown kind or attention), `closed`. TypeScript and Python (`events(since=…, kinds=…, also=…)`, `mascc.aio`: `async for`); Rust: `events(&EventsOptions) → EventStream` (an `Iterator<Item = Result<serde_json::Value>>`, with `next_timeout` and `revision()`; in process it reads the store itself, over a server it is the `Events` call; an unknown kind or attention is an internal error starting with `invalid:`, as a server's `invalid` arrives). |
| `on('landed', fn(event))` | `this` | And every other kind of the stream (TypeScript: but `ready`, which is the harness lander's `ready_to_land`; Python: `on(kind, fn) → handle`; Rust: `on(kind, f) → Result<ListenerId>`, `f` on a thread of its own, `off(id)` stops it): each new event of that kind, of every work, from now on, through `events()`. `on('state', fn)`: each change of a work's state (`event.state`, as `state()` gives it); the stream sends `state` only to subscriptions that name it, which `on('state')` does. |
| `state({ work?, level?, as? })` | `WorkState[]` | Where works stand against their target ([grpc.md](grpc.md#work-state)): `behind` (how many, by whom, their landing sentences), `ahead` (committed; uncommitted when observed), `fits` (would syncing the target in be clean, or the units that would not fit; nothing changes), `landing`, `lander`, `asOf`, `unknown`; one per work. `work`: a transaction id, a workspace id or name, a branch or a task; absent: every open work. `level`: `inner` or `outer` (absent: inner when the store has the work, else outer, from refs and summaries). `as`: whose view (`signals.events`; on the Unix socket only). Errors: `closed`, `invalid` (another level, no such work). Python `state(work=, level=, as_user=)` → list of dicts (also `mascc.aio`); Rust `state(&StateOptions) → Vec<serde_json::Value>` (`invalid` as an internal error starting with `invalid:`). |
| `revision()` | number | The store's revision ([store.md](store.md) §5.1): every store transaction that records events advances it. Errors: `closed`. |
| `reloadPolicy()` | `PolicyReload` | Read the repository's policy files now ([grpc.md](grpc.md#changing-the-policy-while-serving)): `changed` (this call recorded a change, a `policy` event at `revision`), `keys`, `atOnce` (applies to work in progress too), `newWork` (the isolation level, where new workspaces go), `summary` (one sentence), `profile`, `policy` (the effective policy), `before`, `after`, `revision`. Every call reads the files anyway and the server looks at each tick: this is for an answer now. Errors: `closed`, `policy` (a file doesn't load). Python `reload_policy()` (`at_once`, `new_work`), Rust `reload_policy()`. |
| `format(warnings)` | string | The text block the hooks put in the agent's context; `''` for no warnings. Starts with `[mascc]`. Uses `warnings.more`. |
| `close()` | `void` | Stops polling, removes listeners, closes the store. Safe to call twice. After it, every call throws `MasccError` `closed`. Rust: `close() → Result<()>`; dropping the `Mascc` closes it too. |

## `Workspace`

A workspace is an isolated copy of the repository where one piece of work happens ([store.md](store.md) §7). Fields: `id` (stable, unique across machines, never a path), `repository`, `kind` (`git-worktree` or `clone` in this version), `machine`, `locator` (where it is, in its kind's terms: for `git-worktree`, the worktree's root; for `clone`, the clone's root).

## `Transaction`

Read-only fields: `workspaceId` (the id of its workspace; Rust: `workspace_id()`), `session`, `agent` (or null), `task` (or null) (Rust: methods of the same names), and `lease` (Rust: `lease() → Result<Option<Lease>>`): the lease of the workspace's open transaction, `{ state, expiresAt, renewedAt }` (`state`: `active`, `expired` or `none`; epoch ms; the store revision of the last renewal; `expiresAt` null: no lease yet), or null when none is open ([store.md](store.md) §5.2). `observe`, `read`, `sync` and `invalidations` renew it (at most once per tenth of `lease.ttl`). When it expires, the transaction's write locks and task reservation are released and it is `expired` (reason `lease_expired`), not aborted: `commit()` still lands it, and the next call makes it active again (without the locks it lost).

The store holds at most one open transaction per workspace at a time from the SDK's point of view: methods act on the newest open transaction of the workspace (the hooks may have opened it). The first observation opens one if none is open.

### `observe(o: Observation): void`

Records one thing the agent did, as one tool call in the store, and queues warnings for other transactions at once. The call is in the host's event log as a hook event's is, so other hosts learn it at their next sync ([distributed.md](distributed.md) §3 "What is logged, whatever the entry point"); keep the `Mascc` open while the agent works: closing it expires its work, and the warnings others were not yet given about it are withdrawn. Then, if `automation.sync` is `auto`, it may merge the target into the workspace (as `sync()`, within a 3 s budget), when something that landed concerns this transaction. Errors from that sync go to `error` listeners (else they are thrown).

| Kind | Fields |
|---|---|
| `read` | `path` (workspace-relative or absolute); `lines?` (default: whole file); `content?` (default: the file on disk now); `versionBefore?` (git blob id; default: computed from `content`). |
| `write` | `path`; `before?` (text before, `null` = created; Rust: `before: Option<String>` and `created: bool`); `after?` (text after, `null` = deleted; default: the file on disk now; Rust: `after: Option<String>` and `deleted: bool`); `lines?`, `oldLines?` (default: computed from `before`/`after`); `versionBefore?`, `versionAfter?`; `tool?: { name, input }`. Give `before` when you can: it decides which lines and symbols changed. |
| `search` | `pattern` (regex, or a glob with `glob: true`); `matches` (files found); `path?` (default: whole workspace). At landing, mascc checks the search would still find the same files (`phantom`). |

Errors: `closed`; `PolicyError`.

### `invalidations(): Warnings`

What other transactions changed that this one read or calls, most severe first, at most `warn.max_per_delivery`; marks them delivered (each is returned once). `Warnings` is `Warning[]` with `more?: number` (how many are left for the next call) and `asOf: number` (not enumerable: the store revision the invalidations were computed at; each `Warning` has `asOf` too). Rust: `Warnings { warnings, more, as_of }`, which derefs to `[Warning]`; in JSON `{ warnings, more, asOf }`.

`Warning` fields:

| Field | Type | Meaning |
|---|---|---|
| `kind` | `FindingKind` | Usually `stale_read` or `ww`; also the notification kinds `checkpoint`, `landing`, `refresh` (and the finding kinds of an automatic landing's result). |
| `severity` | `high` \| `medium` \| `low` \| `info` | |
| `path` | string \| null | Workspace-relative. |
| `symbol?`, `facet?` | string | The changed symbol that matters most, and what changed: `signature`, `returns`, `body`, `exports`. |
| `from` | `{ agent, workspace }` | Who made the change (each may be null). |
| `text` | string | The sentence the agent reads, and its code lines (`Now:`, `Diff:`, …, then "See their current code"). Not the envelope or the hunks: those are fields, and `format` puts them in the text block (after the code lines, before the last line), as the hook does. |
| `relevant` | boolean | False for a warning recorded but judged unable to affect the work. |
| `read?` | `InvalidatedRead` | `{ path, symbol, via: 'read' \| 'call', lines, usePath?, versionRead, versionNow }`: the read or call this change invalidates, and the git blob ids (or target commit) of the version read and the new version (null when unknown). |
| `createdAt` | number | ms since the epoch. |
| `envelope?` | `Envelope` | What a diff cannot tell: who (`who`: `agent`, `user`, `workspace`, `branch`, and as data never in the text `host` and `work`, the host that continues the other work and its global id `<host>:<id>`, [distributed.md](distributed.md#another-hosts-work-in-a-warning)), why (`why`), its `state` and whether it is `active`, the reads and written lines it touches (`whyYou`), the `order` against this transaction's read and write, `merged`, `blocksLanding`, `todo`, `notOn` ([findings.md](findings.md) "What a warning carries"). Absent for a warning about this transaction's own work. |
| `hunks`, `moreHunks` | `Hunk[]`, number | The hunks of the change that concern this transaction (`{ path, header, lines }`; a warning judged by names), and how many more the change has. |
| `delivery` | string | `interrupt`, `digest` or `silent` (the policy's `signals.delivery`). |

In JSON, `hunks`, `moreHunks` and `delivery` are always there (`[]`, `0`, `""` when empty); `envelope` only when the warning has one. The three SDKs write the same keys.

`Warnings` also has `held?`: the line a delivery ends with when the task's token budget (`signals.budget`) is used up. `format(warnings)` renders all of it as the hook does.

`invalidations({ filter?, digest?, silent? })` (Rust: `invalidations_with(&InvalidationsOptions)`; Python: `invalidations(filter=, digest=, silent=)`): `filter` is a `WarningFilter { paths, names, kinds }` (default: `open`'s `signals` option); the coordinator takes only the warnings that match and keeps the others queued. `digest`, `silent`: also the warnings held at those delivery levels. `open({ signals })` (Python `signals=`, TypeScript `signals`) sets the default filter, and filters the server's `invalidate` events (the `Watch` behind `on('invalidate')`) the same way.

Errors: `closed`; `PolicyError`.

### `read(target, { isolation: 'read-uncommitted' }) → UncommittedRead & { text }`

Rust: `read(target, &ReadOptions::uncommitted())`; `UncommittedRead` has `text` as a field.

Other transactions' uncommitted changes for a file (workspace-relative path) or a symbol, before they land. `text` is what `mascc diff --uncommitted <target>` prints. Recorded as a dirty read: if this transaction later writes code that uses a symbol read this way, it depends on the other transaction (it lands after it, and is warned if that one changes the symbol again or aborts).

`UncommittedRead`: `target`, `kind` (`path` \| `symbol`), `path` (or null), `peers: PeerVersion[]`. `PeerVersion`: `work: { txnId, workspace, branch, who }`, `path`, `symbol`, `renamedFrom?`, `state` (`uncommitted` \| `committed, not landed` \| null), `changedAt`, `green` (`{ at, command, afterLastChange }` or null: their last passing test run), `text` (null: deleted), `lines`, `fileText`, `version` (blob id).

Errors: `unsupported` (any `isolation` other than `read-uncommitted`); `uncommitted-off` (`warn.uncommitted: false`); `closed`.

### `sync() → SyncResult`

Merges the target into the workspace now, if it is safe: no git operation in progress and a clean merge; uncommitted changes are kept uncommitted. Allowed under `automation.sync` `auto` and `advise`; not under `off`.

With `signals.sync_digest` on (the `isolation` profile), a sync that brings the target in also queues its text, with the envelope of each landed work, for the transaction's agent: one digest, delivered at its next step whatever the delivery levels say ([policy.md](policy.md)). Without it, the text is only returned.

- `{ result: 'merged', target, from, head, tip, fastForward, files, landed: [{ txnId, agent, files }], adapt: AdaptItem[], text, ms }`. `AdaptItem`: `{ symbol, path, change, now: { sig, returns } | null, sites: [{ at: "path:line", old }], callers? }`.
- `{ result: 'skipped', reason, target, files, detail, text, ms }`. `reason` (`SyncSkipReason`): `not_clean` (would conflict; `files`), `in_progress_op`, `budget`, `policy` (main checkout, a checkout on the target, a shared checkout, or `automation.sync: off`), `no_change`, `not_relevant`, `failed` (a git step failed and the workspace was restored, or no target).

Errors: `closed`; `PolicyError`. A failure is a `skipped` result, not an exception.

A merge that was made is always returned as `merged`, also when the store then refused to record it (its write lock stayed busy, [store.md](store.md)): the workspace has the target whether or not the store knows. What it refused (the `refresh` event, the advice it answered, its queued text) is kept in `<state dir>/sync-unrecorded/` and recorded once, before anything reads it, by the next call of the repository whose store takes it (an SDK call: `observe`, `sync`, `invalidations`; or a hook event); the queued text is then delivered as it would have been. The same holds for `observe()`'s automatic sync: its `sync` is the merge, not a `sync_error` ([hooks.md](hooks.md) §5; crates/conformance tests/sync.rs, `sdk_a_store_busy_*`).

### `validate({ target?, live? }) → Finding[]`

Would it land? The findings `mascc check` shows for this workspace's open transactions (the landing's validation, under the landing policy: the target's committed policy with the local one, and the `policy` given to `open`), without `callIds` (see [findings.md](findings.md)). `target` default: the branch the workspace was created from. `live`: also compare with other workspaces' unlanded work. Before validating, mascc infers landings and aborts from git (as `mascc check` does).

Errors: `no-target` (no integration branch found); `closed`; `PolicyError`.

### `commit({ target?, force?, dryRun?, accept?, maxAttempts?, noDefer? }) → LandResult`

Validates and lands the transaction, as `mascc land` does. `force`: skip the conflict check (checks still run). `dryRun`: validate, build the merge, run checks, do not land (`would-land`). `accept`: checks for this work. `maxAttempts`: tries when the target moves meanwhile (default 3). `noDefer`: reject instead of waiting.

`LandResult`: `txnId`, `branch`, `target`, `result` (`landed` \| `rejected` \| `would-land` \| `deferred` \| `partial`), `reason`, `summary` (one sentence a harness can show a person as it is, as `mascc land --json` has it, [cli.md](cli.md#mascc-land)), `blocking: Finding[]`, `belowThreshold` (count), `checks: CheckRun[]` (`{ command, source: markers|setup|policy|accumulated|accept, ok, code, ms, timedOut?, output }`), `attempts`, `targetTip`, `candidate`, `notified`, `waitsFor`, `reserved`, `landedCheckpoints`, `held: [{ commit, subject, why }]`, `resolved`, `readVersion?: { linesChecked, uses }`, `adopted?`, `foreignBase?`, `validatedAt?: string[]`, `prepared?: { base, moved }`, `wholeBranch?: { passes: true, heldBy: [{ commit, subject, why }] }` (rejected because the part that could land alone fails a check the whole branch passes: [cli.md](cli.md#mascc-land)), `unrecorded?: string[]` (landed or partial, but the store didn't take its record or some warnings to other work: the landing still happened). A rejection is a result, not an exception. `readsRecorded?: false`: no hook and no observation saw this work, so it was judged from its diff alone and stale reads were not checked (absent when its reads were recorded).

A workspace is known by its branch and its base even if nothing was observed in it: when it has no open transaction and its HEAD has commits the target doesn't have (or uncommitted changes), `commit`, `validate` and `prepare` open one for it from its diff, as `mascc land` does ([cli.md](cli.md#mascc-land), "Work no hook saw"). A harness that commits by itself needs no `observe` and no hooks to land checked work.

`alreadyLanded?: { by, at, commit }`: the work had landed already, so nothing was done now and `result` is `landed` (below).

Errors: `no-target`; `no-transaction` (no open transaction in the workspace, nothing ahead of the target, and its last work did not land); `closed`; `PolicyError` (an invalid landing policy, before anything else); `connection` (the connection was lost before the answer: send `commit()` again, below).

**Landing work twice.** A work lands once; whoever asks for its landing again gets that landing as the answer, never a rejection, a `no-transaction` or a `conflict` over the target's move it made: `result: landed` with `alreadyLanded: { by, at, commit }` (`by`: `commit()`, `mascc land`, or `mascc's automatic landing (automation.landing: on-turn)`; `at`: when, epoch ms; `commit`: the commit it landed as), `summary` "The changes were already in main: commit() landed them.". This holds while the workspace has nothing new for the target since that landing (new commits are new work, and land). Three cases make it matter:

- **A lost connection.** `commit()` whose connection was lost before the answer fails with code `connection` (`lost`: true; "it may have been done"). Send `commit()` again, with the same options: if the first landed, the second answers that landing (`alreadyLanded.by` is `commit()`); if it did not, the second lands now (or is rejected, as the first would have been). Nothing lands twice. A `commit()` with `expect` sent again is answered the same way when the first landed (not `conflict`).
- **Two callers.** Two harness processes (or a harness and `mascc land`) that land the same work: one lands, the other is told.
- **mascc's own landing and the harness's.** With `automation.landing` `on-turn` or `on-done` (for the repository, or for an owner in `automation.owners`), mascc lands work by itself when the agent's turn or session ends, if the work is committed then (its runner, started by the `Stop` event; spec/policy.md). `automation.lander: harness` does not turn that off: `lander` says who lands *when mascc does not* (`manual`), and what the agent is told. So a harness that calls `commit()` at the end of a turn while the owner's landing is `on-turn` is a second lander. A `commit()` that comes while mascc's landing of the same work runs waits for it (at most the landing's timeout and a minute), then answers what it did: `alreadyLanded.by` `mascc's automatic landing (automation.landing: on-turn)` when it landed, or its own landing when mascc's did not land (a rejection by mascc is not reused: the harness's landing checks again). A `commit()` that comes first lands; mascc's runner then finds nothing open and does nothing.

Who should land, then: a harness that commits the agent's work itself (after `Stop`) is the lander; for it, `automation.landing: manual` (or no `on-turn` owner) says so, and mascc's runner never starts. `on-turn` is for harnesses that do not land: the agent commits, and mascc lands when the turn ends. Both together are safe (above), and that is what a harness that keeps the owner's setting `on-turn` for its own decisions (the end of whose turns land) gets.

### `prepare({ target? }) → { id, prepared, target, summary, base, blocking, findings }`

Two-phase commit's prepare, as `mascc prepare` does it ([cli.md](cli.md#mascc-prepare)): validate the newest open transaction as `validate()` does (the landing's validation, under the landing policy); if no finding blocks (a rule at `error`), record it as prepared with the target commit it was validated against (`base`). The transaction **stays open** and keeps its write locks either way; a new write puts it back to active. Preparing renews its lease. The result has the fields of `mascc prepare --json` (`txnId` is `id`); `blocking` and `findings` are `Finding[]`; `readsRecorded?: false` as for `commit`. `summary`: one sentence a harness can show a person as it is, as `commit()`'s ([cli.md](cli.md#mascc-prepare)): "The changes are ready to land in main (validated; its checks run when it lands)." or "The changes are not ready to land in main: <the main reason>." with "(and <n> more problems)".

Errors: `no-transaction` (no open transaction in the workspace); `no-target`; `closed`; `PolicyError`.

### `abort({ reason?, redo? }) → { id, released, readersWarned }`

Aborts the newest open transaction, as `mascc abort` does: status `aborted`, write locks released, its task's landing reservation released unless `redo: true` (the task will be done again). (The TypeScript SDK also took `release: false`, the old spelling of `redo`; the Rust SDK does not.) Every open transaction that read its unlanded changes (with `read()` or in a warning that showed it) is warned in `mascc abort`'s words ("txn #<id>, <work>, was aborted: its unlanded work will never land. …"); `readersWarned` lists them. `released` says whether a reservation was released.

Errors: `no-transaction`; `closed`.

## `hook(payload, { agent?, owner?, task?, workspace?, sync?, harness?, cwd? }) → { exit, stdout, stderr, output }` and `endTurn(cwd, session, options?)`

On `Mascc` (TypeScript `hook`, `endTurn`; Python `hook`, `end_turn`; not in the Rust SDK). A harness's hook payload (Claude Code's or Codex's hook input, as `mascc hook` reads it on stdin), run by the server as `mascc hook` would ([grpc.md](grpc.md) "What the hook does with a server"), with this identity instead of an environment: `agent` (`MASCC_AGENT`), `owner` (`MASCC_OWNER`), `task` (`MASCC_TASK`), `workspace` (`MASCC_WORKSPACE`, a workspace id), `sync` (`MASCC_SYNC`), `harness` (`claude-code`, the default, or `codex`: `mascc hook --agent`). `cwd`: the payload's `cwd` by default. No process per event, and one server for every agent and user of the repository. The answer is what the hook would print: `stdout` (its JSON: `output`, e.g. `hookSpecificOutput.additionalContext` or a deny), `stderr`, `exit`. `endTurn` is the `Stop` event of `session` in the workspace at `cwd`: the end of a turn for a harness that runs no hooks (the Codex SDK); with `automation.landing: on-turn` it lands the workspace's committed work. A harness that runs no hooks should end every turn this way, whatever `automation.landing` says: until a session's turn ends, a session of another owner (or one with no owner) in the same checkout holds back the sync and the end-of-turn landing there; one of the same owner does so only while it is active (an event in the last 2 s, or a tool call in flight). Errors: `closed`; `unsupported` (over TCP: a clone on another machine forwards its events).

On `Mascc`, also (TypeScript): `on('ready', fn(event, txn))`, the `ready_to_land` events of `automation.lander: harness` ([policy.md](policy.md)), and `on('unprepared', fn(event, txn))`, the `unprepare` events: a write put a prepared transaction back to active, so a review prepared before is void (with `lander: harness` the agent is not told; the harness prepares again); Python: `on_event`. `invalidations()` gives `noCommands` (Python `no_commands`) true with `lander: harness`: its texts name no mascc command, and `format()` adds none.

## `MasccError` codes

| Code | Thrown by | When |
|---|---|---|
| `not-a-repository` | `open` | `repoDir` is not inside a git repository. |
| `not-enabled` | `open` | mascc is not enabled for the repository and `create` is false. |
| `not-a-workspace` | `begin`, `workspaces.register`, any call of a transaction | The directory is not inside a workspace of the opened repository; the workspace id is not one the store knows; the transaction's workspace is on another machine. |
| `no-target` | `validate`, `commit`, `prepare` | No integration branch found (no `target` option, none recorded for the workspace, none in the policy or store). |
| `no-transaction` | `commit`, `prepare`, `abort` | No open transaction in the workspace (for `commit`: and its last work did not land; one that landed is answered with that landing, "Landing work twice"). |
| `closed` | every method after `close()` | |
| `uncommitted-off` | `read` | `warn.uncommitted` is false. |
| `unsupported` | `read` | An isolation other than `read-uncommitted`. |
| `workspace-broken` | `sync`, `validate`, `prepare`, `commit` | The workspace's git link is broken: a git worktree whose `.git` file points to a git directory that is gone (pruned, or the repository replaced or re-initialised), a folder that is no longer a worktree of the repository (no `.git`, or another repository's), its branch gone, or its HEAD with no history in common with the target. The message is one sentence for a person (`The workspace /w/a is not a git worktree of /repo any more: its .git file points to /repo/.git/worktrees/a, which is missing, so mascc can't sync or land it.`). mascc never takes such a folder for the main checkout, and never lands work with no history in common with the target. |

Other errors: `PolicyError` (invalid policy file or object; Rust `Error::Policy`), and plain `Error` for internal failures (for example a git command that fails; Rust `Error::Internal`). A conforming build keeps these codes as strings, unchanged (Rust: `ErrorCode::as_str`).

## Rust names

The Rust SDK keeps the semantics above; it differs in spelling and in the async model:

- Calls are synchronous and return `Result<T, Error>` (in the TypeScript client, every call returns a promise). `Mascc` and `Transaction` are `Send + Sync`; a `Transaction` is a cheap handle (clones are the same transaction).
- snake_case names: `policy_files`, `poll_ms`, `dry_run`, `max_attempts`, `no_defer`, `old_lines`, `version_before`, `version_after`, `readers_warned`, `expires_at`, `renewed_at`, `as_of`, `created_at`. The JSON keeps the camelCase names.
- Events: `on('invalidate', fn)` → `on_invalidate(f)`, `on('error', fn)` → `on_error(f)`, `off(event, fn)` → `off(ListenerId)`.
- Options are structs (`BeginOptions::new(workspace).agent(..)`, `LandOptions { .. }`, `PrepareOptions`, `AbortOptions`, `ReadOptions::uncommitted()`); observations are `ReadObservation`, `WriteObservation`, `SearchObservation` (`Into<Observation>`). A write's `before: null` is `created: true`, its `after: null` is `deleted: true`.
- `lease` is the method `lease()`; `Warnings` is a struct (`warnings`, `more`, `as_of`) that derefs to `[Warning]`; `read()` returns `UncommittedRead` with its `text`.
- Enums for closed sets: `LandOutcome` (`landed`, `rejected`, `would-land`, `deferred`, `partial`), `SyncSkipReason`, `LeaseState`, `SyncResult::{Merged, Skipped}`. Severities and finding kinds stay strings.
- `Mascc::with_backend` runs the same API over another `Backend`: the client of `mascc serve`.
