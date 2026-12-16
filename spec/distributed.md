# Distributed coordination

This specification describes how stig exchanges observations between hosts working on one Git repository. Independent stores are experimental. A disconnected host sees its own state until it receives updates. For a shared live view, use [one coordinator](../docs/several-machines.md). The [board](board.md) has a separate service for coordinating tasks across hosts.

Words: **MUST** is a requirement on any build of mascc; **contract** means other programs may depend on it. A section
marked *(planned)* states the design that later work builds; what is built today is marked **built**, with its tests.

Two backends carry the shared state:

- **git**, the default: the git server the hosts already share. No infrastructure beyond it.
- **database**, opt-in, later: a shared Postgres.

Either way it extends what one machine does today. Hooks, commands and SDKs keep talking to a **local store** (SQLite,
[store.md](store.md)) at local speed. A **sync** per host keeps that store in step with the others through the
backend. All analysis, warnings and delivery stay the local code they are.

## Status

| Part | State |
|---|---|
| Global work ids, the store's host, the hybrid logical clock, the per-host event log (schema 17) | **built** |
| The log format: `hook` and `txn` entries, batches (`events.jsonl`), `mascc sync export` / `apply` as files | **built** |
| Versions: the log format apart from the store's schema; a newer format stops its host's log until an upgrade, an unknown kind is skipped (§3 "Versions") | **built** |
| Warning ids from task keys, else global ids | **built** |
| Another host's work in a warning: the one-machine verdict in `full` and `metadata`, `other.task`/`host`/`work` | **built** (§2) |
| The same verdict when a host applies another's log before its agent touches the lines; a call id is its session's | **built** (§2 "Applied before touched") |
| `mascc sync --once` and the daemon over git refs (transports `git`, `command`, the host's `--refs-in`/`--refs-out`); the store's object database; a store shared by several bare repositories of one remote | **built** (git-sync) |
| Locks and reservations as compare-and-swap refs | *(planned: cas-locks)* |
| Landing across hosts: pull before the check, CAS on the target | *(planned: distributed-landing)* |
| The content policy: `sync.content: full\|metadata`, host-enforced (`MASCC_SYNC_CONTENT`, `--content`), per work; `state` entries with symbol lists | **built** (metadata-policy) |
| Attach with no directory, host-supplied state, read versions (§11 item 6) | **built** |
| One task key is one work across hosts: another host's attach continues the work, `workspace release --task` (review R9) | **built** (task-handoff) |
| Two hosts that attached one task before either knew of the other's work end with one work: the later joins the earlier (review R9) | **built** (handoff-merge) |
| What a host system needs beyond (SuperTag's M3–M9): `land --record` of a commit not here yet, `--refs-in` as a git directory and bundles without the remote's history (`--have`), the store made at its first use under `MASCC_STORE`, hooks that never sync on their own, `sync adopt`, `sync remote-id`, `findings --all --hosts` | **built** (host-followups) |
| Local packing and Git checkpoints | **built** (explicit maintenance). Liveness and cleanup of dead hosts remain planned. |
| The database transport | *(later)* |

## 1. Model: one replicated log, local materialised stores

1. **Every host owns a log**: an append-only sequence of the events its store records:
   - sessions and their ends;
   - calls with their reads and writes (paths, line ranges, versions read and written);
   - attaches, holds and resumes;
   - prepares, landings and aborts;
   - warnings delivered (which session was shown which warning).

   A host writes only its own log, so logs never conflict.
2. **Every host's store is the merge of all logs.**
   - It applies its own events at once, in the hook or the command, as on one machine, and logs them in the same
     store transaction.
   - It applies other hosts' events as the sync brings them, through the path a coordinator uses for a clone's
     forwarded events (crates/stig/hooks `hook::apply_forwarded`, [grpc.md](grpc.md) "The forwarding process"), and
     runs on them the same notification pass a local event triggers.
   - Others' works appear as works of their host, in workspaces of their machine (`workspace.machine`).
3. **Content travels as git objects** (built for attached works): a work's in-progress state is its work-in-progress
   commit ([store.md](store.md) §7.1) under `refs/mascc/wip/<workspace id>`; committed work is in ordinary branches; a
   reader on another host fetches the objects into its store's object database and reads files, diffs and symbols from
   them, as a coordinator reads a clone (an attached work of another host: the first parent of its wip ref there).
4. **Shared mutable state is compare-and-swap on the backend** *(planned)*. Whatever must have one winner is a ref
   updated with `push --force-with-lease` (a rejected push means someone else won): write locks (`deny`/`ask` rules),
   reservations, the landing claim on the target. Every other piece of state is derived from the logs.

**A work another host continues changes only through that host's log** (built; a work's host continues it unless
another host's attach of its task took it over, §2 "A work's current host"). This store records none of its events
itself: not an expiry by this store's clock (`lease::expire_leases` skips it), not an abort or a commit that its
lifecycle check would infer from git (`lifecycle::sync_lifecycle` skips it), not an event a command or the hook would
add to it (`insert_txn_event` and `set_txn_status` leave it unchanged). Its host decides, and logs what it decided.
Notifications are not logged: each store derives its own from the events, as one machine would.

## 2. Ids and clocks

### The store's host (built)

A store belongs to one **host**: `meta.host`, `$MASCC_MACHINE` of the process that made the store or migrated it to
schema 17 (`local` when unset). It stays the store's host after; a later process with another `$MASCC_MACHINE` still
records under it; but `mascc sync` refuses to run when `$MASCC_MACHINE` is set to another id (built: a store syncs
as one host; `mascc sync rehost --to <id>` renames it explicitly, below). `<host>` MUST match `[A-Za-z0-9][A-Za-z0-9._-]{0,63}`: 1–64 characters, starting with a letter or
digit, not ending in `.lock`, with no `..`. That makes it one safe ref component. Hosts that namespace join the parts
with `.` (SuperTag: `<deployment>.<host id>`). `$MASCC_MACHINE` MUST be unique per repository. The sync rejects an invalid host with a clear error and never
rewrites it (built); every log commit names the store that wrote it (`Mascc-Store`), and a host's log on the remote
written by another store is an error at the next exchange (built: two stores took one host id).

**Re-enrollment** (built). `mascc sync rehost --to <id>` gives the store another host id: its own works (`txn.host`)
and its own log entries are renamed, and `meta.host` set. It is refused once the store's log is on the remote (other
hosts know its works as `<old>:<id>`; `--force` does it anyway, and they will see new works), and when the store has
entries of `<id>` applied from another host.

### Global work ids (built)

A work (`txn`) is `(host, local id)`: the host whose log recorded it and its id there, written `<host>:<id>`
(`m1:7`). Columns `txn.host`, `txn.host_id` (store.md §4, v17); a work made on this host has `host` = the store's
host and `host_id` = its own `id`; a work of another host has that host's values, and a local `id` of this store's.
`(host, host_id)` is unique. The local `id` stays what `txn #<id>` shows on this host. Task keys stay the host's and
are unchanged.

### A work's current host (built)

**One task key is one work across hosts** (review R9). A host's attached work belongs to its task, not to the host: when
the task's attempt moves to another host, that host continues the same logical work.

- **Continuing.** When host B attaches a task (`mascc workspace attach --task <key>`, [cli.md](cli.md#mascc-workspace))
  and its store has an open work of the task in an attached workspace that another host began (A, learnt from A's log)
  while the task has no attachment on B, B's attach continues that work: the same workspace id (A's), the same global
  id (`A:<id>`), and B its **current host** (`txn.current_host`, [store.md](store.md) §4, v19). Its `attach` event
  says so (`detail.handoff: {"from": <the host that continued it>}`) and is logged by B with the work (`work.currentHost:
  B`). From then on B records and logs the work's events, as its own: its hook events, its expiry, its landing, its
  work-in-progress ref (B fast-forwards `refs/mascc/wip/<workspace id>` from A's last commit). B's attach ends the work's
  sessions it knew of from A's log (`reattached`), so their undelivered warnings go to the work's next session on B,
  with their ids.
- **The earlier host stops.** A applies B's entry (§3 "Applying"): the work's current host is B, its workspace is where
  B has it (machine, locator), A's sessions of it are superseded (`end_reason` `superseded`), and A's attachment of it
  closes (its private git dir goes; the workspace row stays, B's now). A records and logs nothing of the work after
  that, as for any work of another host: no expiry, no lifecycle, no wip ref (A no longer deletes the ref either: an
  open work continues there). A hook event of A's in the closed attachment is not recorded (a closed attachment is no
  workspace, [hooks.md](hooks.md) "Which workspace").
- **Ordering.** The entry that made a host current stamps the work with its hybrid logical clock (`txn.current_hlc`). A
  host's `attach` with `handoff` takes the work over where it is applied when its clock is later than that stamp
  (equal clocks: the greater host id), so two hosts continuing one work at once end the same on every host (the
  later); the other learns it lost as A did. Any other entry of a host that no longer continues the work is
  **stale** where it is applied and changes nothing: a `txn` entry always, a `hook` or `state` entry when its clock is
  later than the stamp (made after the handoff, before its host learnt of it); the work's earlier events, from before
  the handoff, are applied as ever.
- **No warnings between works of one task key on two hosts.** A warning (a `notification`) is never queued between two
  works that have the same task key and two hosts (their global ids' hosts or their current hosts differ; store.md
  `enqueue_notification`): they are one task's attempt seen twice (two hosts attached it before either knew of the
  other's work). The rule is scoped to works of two hosts (decision 2026-12-13): on one host, a retry of a task in a
  new workspace while its earlier attempt's work is still open is a real concurrent writer, and is still told of that
  work's uncommitted lines, as before. One work is never warned about its own earlier lines either: they are its own,
  whichever host recorded them. Warnings between a third work and the moved work keep their ids on every host (the id
  names the task key, §2 "Warning ids").
- **`mascc workspace release --task <key>`**: the explicit handoff. The host that continues the work gives it up: a
  `release` event, logged with no current host (`work.currentHost: ""`); its sessions there end (`released`), its
  attachment there closes, and the work stays open, under its global id, continued by no host, until an attach of the
  task on any host (this one too) continues it (`handoff.from: null`). A host that does not continue the work can't
  release it.

**The handoff window.** Between B's attach and A's next sync, both hosts have the work open as their own (A has not
seen B's attach). What A's session does in that window is still the work's on A: A records and logs it as ever (its
writes, the warnings it delivers). Everywhere else those entries are stale (later than B's takeover by their clock):
B and any third host drop them, so B's attempt is never warned of them, and a third work is warned of the work's
lines as B has them (B's directory and its work in progress). When A applies B's entry, A's session is superseded and
its attachment closes; A's agent's next event that can carry a message (a tool's result, a prompt, a session's start)
is told once that the task's work continues on host B and that its work here is no longer recorded or checked, and
nothing of it is recorded. A warning A's session was shown in the window is A's delivery only: B shows its own copy to
its session, and A (which no longer continues the work) may keep the work's copy queued in its feed.

**Ending a work another host continues.** Only the host that continues a work ends it: `land --record` and `abort
--task` of the task on another host are refused (exit 2) with `the task <key>'s work (<global id>) is continued by host
<h> now, not this one (<me>): that host records its landing (…)` (`… that host aborts it …`); of a released work, with
`… was released, and no host continues it: attach the task on this host first (…)`. Nothing changes there; the host that
continues the work ends it, and the others learn it from its log. (`land --record` of another host's `metadata` work
keeps its own message, §7.)

#### Two works of one task (built)

Two hosts that attach one task before either has applied the other's log each begin a work of it (each attach found no
work of the task to continue). They end as one work, on every host:

- **Which is the one work.** A work's **begin clock** is the clock of its first entry in its host's log. Of two works of
  one task key in attached workspaces, begun by two hosts, the one with the earlier (begin clock, host) is the task's
  one work; the other **joins** it, unless the earlier had ended (by its log, at an earlier clock) before the later
  began: a new attempt after a landing or an abort stays a work of its own.
- **Joining** closes the later work: status `aborted`, an `abort` event with `detail: {"reason": "joined", "joined":
  {"into": <the one work's global id>}}`, its sessions superseded, the readers of its changes told as for an abort (its
  undelivered warnings to others withdrawn). Its events stay (its calls, accesses and events, as recorded). Every host
  derives it alike when it applies the other's log, at the end of a `mascc sync` exchange (`--json` `joined: [{work,
  into, here}…]`, `here`: this host continued the joined work) or `mascc sync apply`: no host logs it, and the joined
  work's later entries (its host's, made before it learnt of the join) never reopen it: its `txn` entries are recorded
  as events, and its `hook` and `state` entries change nothing.
- **Deciding only what is known.** Whether the earlier work had ended by the later's begin is known once the log of the
  host that continues it reached a later clock here: an entry of it, or the clock its last batch names (`Mascc-Hlc`,
  the host's clock when it pushed, ticked to its wall time then, so any later entry of that host passes it). Until
  then the join waits for a later exchange. So two hosts decide the same whichever applies the other's log first.
- **On the host of the joined work.** Its session there is superseded, and nothing more of it is recorded. The agent's
  next event that can carry a message (a session's start, a prompt, a tool's result), in that session or any later one
  in that workspace, is told once: `[mascc] The task <key> was attached on host <h> too, before this host knew of it, and
  its work there began first: that is the task's one work, and this session's work here joined it. What it did here is
  kept, and no longer recorded or checked, and other agents are not told of it. Stop here; attach the task again on
  this host to continue its work here.` Its attachment closes at the end of the first exchange whose push carried its
  last state: its work-in-progress ref (`refs/mascc/wip/<its workspace id>`) stays on the remote while the one work is
  open (its owner deletes it once that work ended, as for any ended work). Attaching the task again on that host
  continues the one work, as any handoff does (its workspace, current host this host).
- **The one work** is unchanged: its host keeps continuing it, and is never warned of the joined work (works of one task
  key on two hosts never are, above), before or after the join.

**What this does not do.** A released work that no host continues stays open (no host's clock expires it) until a host
attaches its task. Events a former host recorded after the handoff, before it learnt of it, are dropped elsewhere (they
are its log's still). A joined work that its host landed or aborted before it learnt of the join ends as its log says
(its status the same on every host; a host that joined it first also keeps the join's `abort` event). The content of
the joined work is not merged into the one work: what its host did is in its work-in-progress ref and its events.

*Tests:* conformance `distributed_handoff.rs`:
`an_attempt_moves_from_one_host_to_another_mid_session_and_continues_the_same_work` (two hosts: the attempt moves from
ha to hb mid-session; hb's attach is the same workspace and global id; the third work's queued warning is told on hb
under its id; hb is never warned about the attempt's lines on ha; ha writes once more in the window, recorded on ha and
dropped on hb, where the attempt changing that line is not warned; ha's session superseded and told once, its
attachment closed, the wip ref hb's, nothing more of the work in ha's log; a new clash with the third work has one id
on both hosts),
`a_released_work_is_continued_by_the_next_attach_on_any_host`,
`two_hosts_attaching_one_task_before_syncing_end_with_one_work_the_earlier_host_pushing_first` and
`…_the_later_host_pushing_first` (the two orders of apply: one open work, the earlier, on both hosts; the later joined,
with its event and its calls kept, logged by no host; never warned against each other; the joined host's attachment
closed, its agent told once and nothing more recorded; its wip ref kept on the remote; a third work warned of the one
work's lines and not of the joined one's; an attach on the joined host continues the one work),
`the_former_host_can_t_record_the_landing_of_a_work_another_host_continues` (`land --record` and `abort --task` refused
on the former host, naming hb; hb records it, ha learns it); mascc-stig-store `tests.rs`
(`a_task_s_work_continued_on_another_host_keeps_its_id_and_its_earlier_host_stops_recording_it`,
`two_hosts_taking_over_one_work_end_the_same_on_every_host`, `works_of_one_task_key_are_never_warned_against_each_other`,
`two_hosts_works_of_one_task_begun_before_either_knew_end_as_the_earlier_on_every_host` (undecided until the earlier
host's clock is known past the later's begin; never reopened; its events kept),
`a_task_s_work_that_ended_before_another_host_began_its_own_is_not_joined`).

### The hybrid logical clock (built)

Every logged event carries a **hybrid logical clock** (HLC): one integer, `(wall ms << 16) + counter`. A store keeps
its clock in `revision.hlc`. Recording an event of its own sets the clock to `max(clock + 1, now << 16)`; applying an
event of another host sets it to `max(clock + 1, event's hlc + 1, now << 16)`. So the clock never goes back, never
falls behind an event seen, and stays near wall time; two events of one host are ordered by their HLC whatever the
skew of its wall clock. The event's own HLC is the one its host gave it; the store keeps it with the event's entry
(`event_log.hlc`), and the entry's revision (`event_log.rev`) joins it to the rows the event recorded (their revision
columns, store.md §5.1).

Within one store the rules that order two events compare revisions (store.md §5.1), and an applied event takes the
revision of the transaction that applies it: events of one host keep their order, and events of two hosts are
ordered as this store learnt them. *(planned: read-before-change and told-before-wrote across hosts compare HLCs, so
they survive clock skew and the order of arrival.)*

### Warning ids (built)

A warning's id (hooks.md "The answer for a host") hashes this work and the other work, the kind, the path and the
place; a work is named by its **task key, else its global id**. So every host whose store has both works names the
same clash the same. *Tests:* `distributed.rs` `a_warning_between_tasks_has_the_same_id_on_every_host_and_on_one_machine`
(task keys: the same id on two hosts and on one machine), `two_hosts_exchange_logs_and_each_store_says_what_one_machine_says`
(global ids: the same on both hosts).

### Another host's work in a warning (built)

A warning about a work of another host is the warning one machine gives about the same two works after the same steps,
under `sync.content: full` and `metadata` alike (M11, SuperTag's two-host test):

- **The same verdict.** The same kind, host severity (`conflict` for the same lines changed by both), mascc's severity
  (`rank`), tier, lines, `blocksLanding` and id. The same lines changed by both are a conflict for whoever integrates
  second, whatever precision the pair was judged at: by names where the other work's text is at hand (one machine,
  `full`), by lines where it is not (`metadata`). Both say "Whoever integrates second will have to resolve a conflict
  there", and the envelope says that the two changes overlap and conflict when the second lands, never that they "will
  be combined when both land" (that is for other lines of one file; [findings.md](findings.md) "What a warning
  carries"). Before, a pair judged by names said what each changed and no verdict, and every envelope said the changes
  would be combined.
- **Who the other work is, as data** (hooks.md "The answer for a host", the findings feed, schemas/warning.json):
  `other.task`, its task key, the same on every host (an attached work has its attach's key also when its hooks have no
  `MASCC_TASK`: before, such a work had no key on its own host, so its warnings named none, and their ids were keyed by
  the global id on one machine and by the task on another); `other.host`, the host that continues it now (§2 "A work's
  current host"; null for a released work); `other.work`, its global id `<host>:<id>`. The JSON envelope of
  `status --warnings --json` has the same two in `who` (`host`, `work`), and so has a `Warning`'s envelope in the gRPC API and the SDKs (`EnvelopeWho.host`, `.work`; Python `who.host`, `who.work`; TypeScript `who.host?`, `who.work?`), unset when the warning is about no work of the store. No agent-facing text names any of them. *Tests:* sdk/python `test_hosts.py`, sdk/typescript `hosts.test.ts` (two hosts through `mascc sync --once`, the SDK on each: the warning's envelope on hb names `ha` and `ha:<id>`).
- **A hook run from the state repository records.** A host whose hooks run with the bare state repository as their
  directory (`MASCC_REPO`, `MASCC_WORKSPACE`, a generic event with no `cwd`) has them recorded as from any other
  directory. Before, a bare repository was taken for a git worktree whose link broke, and nothing was recorded, without
  a word (spec/hooks.md "MASCC_STRICT" did not catch it).

**What this does not do.** The text names an attached work of another host by its agent and its workspace's directory
name (`alice (workspace attempt-a)`), where one machine says `alice (an attached work)` with its labels: the labels an
attach gave are kept on its host only. The SDK envelope carries `host` and `work` on `who`. Use `status --warnings --task` when the attachment has no directory.

*Tests:* conformance `distributed_conflict.rs`
(`a_same_lines_replacement_on_two_hosts_is_the_one_machine_conflict_in_full_and_metadata_mode`,
`a_work_attached_for_a_task_has_its_key_without_mascc_task_on_every_host`,
`a_same_lines_conflict_through_the_generic_hook_and_shared_stores_names_the_other_task`: SuperTag's setup, shared stores,
the generic hook run from the state repository, with a directory and with none), `signals.rs`, `warning_claims.rs`;
mascc-stig-live `names.rs` and `envelope.rs` unit tests; the SDKs' envelope text tests.

### Applied before touched (built)

The order of the steps does not change what an agent is told (M11 follow-up, SuperTag's two-host test). Host a's agent
reads and replaces lines 10–20 of a file, and a syncs; host b attaches its own work (before or after) and applies a's
log (`mascc sync --once`, or `--refs-in` from a state repository that has fetched the remote's `refs/heads/*` with
`refs/mascc/*`, a's delivered branch among them); only then does b's agent read those lines and replace them. b's read
is told what one machine tells: a `stale_read` (awareness) naming a's work, `other.task` a's key, never "You changed"
(b changed nothing); b's replacement is the same-lines `ww` conflict, with the one-machine kind, severity, rank and id
and "Whoever integrates second will have to resolve a conflict there". The earlier order (b writes, then applies a's
log) is told as before.

**A call is its session's.** The cause was a call id shared by two sessions. A host may number its agents' calls per
session (`c-1`, `c-2`, …: SuperTag does), so a's and b's read are both `c-1`. A store kept a call under its bare id, so
b's pre took a's applied call for its own (the store's call of that key, any session), and b's read and write were
recorded as a's calls: b's read then found "its own" write of lines 10–20 (awareness, "You changed"), and b's write was
a's. Now a pre and a post pair only with an open call of their own session and id ([hooks.md](hooks.md) §2 "A call's
id"): another session's call, of this host or applied from another host's log, is never theirs, nor is a call that
ended. The same holds on one machine, where two sessions numbering their calls alike collided the same way.

*Tests:* conformance `distributed_conflict.rs`
(`a_log_applied_before_the_agent_touches_the_lines_warns_as_on_one_machine`: SuperTag's order and ids, the delivered
branch and `--refs-in`, `full` and `metadata`, with a directory and none;
`a_log_applied_before_the_agent_touches_the_lines_warns_as_on_one_machine_however_it_arrives`: per-session ids, `sync`,
b attached before or after the apply; `numbered_call_ids_on_two_hosts_are_two_calls`: the earlier order),
`generic_hook.rs` (`a_call_id_names_one_open_call_of_its_session`).

## 3. The log format (built)

A store's log is the table `event_log` (store.md §9): this host's entries, and the entries applied from other hosts'
logs, each once. An entry:

| Field | What |
|---|---|
| `host` | the host whose log it is |
| `seq` | its host's sequence number: 1, 2, 3, … in the order recorded, no gap |
| `hlc` | its hybrid logical clock on its host |
| `ts` | its wall time on its host (ms): the time of what it records |
| `kind` | `hook`, `txn` or `state`; a reader skips a kind it doesn't know ("Versions" below) |
| `work` | the global id of the work it is about, when known |
| `body` | JSON, by kind (below) |

An entry is appended in the store transaction that records its event, so a store has an event's rows iff its log has
its entry, and an applied entry is recorded in the transaction that applies it (applied once).

**`hook`**: a hook event, in the forwarded-event format of [grpc.md](grpc.md) "The forwarding process" (what another
host needs to record it as this one did, never reading its workspace):

- `args` (`["--agent", <kind>]`), `input` (the payload as recorded: the harness-neutral shape, a `tool_response`
  string longer than 2048 bytes cut, with `…`), `head`, `branch`, `agentLabel`, `task`;
- `capture`: `preState` (PreToolUse: the files before the call), `accesses` (PostToolUse: its reads, writes and
  searches, `AccessRecord`s), `denied` (PreToolUse: the reason a write lock denied it);
- `shown`: the warnings this event delivered, as every host can find them: `{session, kind, path, work, other}`
  (the session told, the finding id, the path, and the two works by global id);
- `workspace`: `{id, kind, machine, locator}` (`locator`: in the store only; an export drops it, §7 "Machine-local
  identifiers").

An SDK `observe` (including over gRPC) uses this same entry with `--agent sdk` and a completed `PostToolUse` call. Its captured accesses, session and work identity travel together. The synthetic payload omits tool inputs, source text and responses. Older readers can apply the accesses but may display the default harness label.

**What is logged, whatever the entry point** (built). The log is the one path by which another host, an export and a
replay learn a store's events, so every access and every event of a work is in it, in the store transaction that
records it, however it came in:

| Entry point | Logged as |
|---|---|
| a harness's hook, a generic host's (`mascc hook`), `Mascc.hook` through the server, a clone's event a coordinator applied | `hook` |
| an SDK `observe` (Rust in process, Python and TypeScript over gRPC) | `hook` (`--agent sdk`, above) |
| `begin`'s first call, `commit`, `prepare`, `abort`, an expiry, `workspace attach`, `hold`, `resume`, `land`, a sync's `refresh`: every `txn_event` | `txn` |
| a work's published state under `metadata` | `state` |

An access is logged as the store records it: of a workspace, with its path relative to the workspace's root. An SDK
observation in an attached workspace names the workspace's own files, also when the server's view of the repository
predates the attach; an access outside every workspace of the repository (`scope: external`) never leaves its host (§7
"Machine-local identifiers"), so it is the agent's own business there.

Not logged, by decision: peeks, the record that an agent looked at another work's uncommitted version (`mascc read`,
an SDK `read`, a warning that showed a peer's code). They serve the reader's landing check and abort notices
("you read its uncommitted changes"), and the reader's work is always of the host that recorded the peek, which
learns the peer's abort or expiry from the peer's log. A session's
owner (`begin({ owner })`) stays on its host too; the agent label it names travels with each `hook` entry
(`agentLabel`). Neither costs the hook anything: the log entry of an event is one row in the transaction that records
it.

An SDK closed (`close()`, or its process gone) revokes its sessions' leases: their open works expire (a logged `txn`
`expire`), and an expired work's warnings not yet delivered to others are withdrawn, on every host as on one machine.
A host whose agents report through the SDK keeps it open while they work.

*Tests:* sdk/python `test_hosts.py` and sdk/typescript `hosts.test.ts`
(`an agent that reports only through observe() is warned about on the other host`: two hosts, an attached work on each,
`begin` and `observe` only, `mascc sync --once` both ways; each agent's warning names the other's host and global id);
mascc-stig-sdk `events.rs` (`sdk_observations_replay_once_on_another_store`,
`an_attached_work_s_observations_are_logged_as_its_files`: a server opened before the attach).

Every hook event recorded in a workspace is logged: of a harness's hook, a generic host's, one a server ran, and a
clone's event a coordinator applied (the coordinator is the host that recorded it).

**`txn`**: an event of a work of this host (a row of `txn_event`: `begin`, `refresh`, `prepare`, `commit`, `abort`,
`expire`, `attach`, `hold`, `resume`, …): `event`, `detail` (its `detail_json`), and `work`, the work as it is then:
`{id (global), branch, baseCommit, status, beganAt, endedAt, policy, taskKey, content, currentHost, workspace: {id, kind, machine,
locator, branch, baseCommit, target, origin, name, taskKey, createdAt, removedAt, user}}` (`locator` in the store
only, §7 "Machine-local identifiers"; `user`: set only when given explicitly, below; `content`: `full` or
`metadata`, §7; a host that applies it records it, only ever tightening; `currentHost`: the host that continues the
work, §2 "A work's current host", `""` when released). Every `txn_event` of a work this host continues is logged,
whatever recorded it (the hook, a command, the background runner).

**`state`** (§7): a work's files under `sync.content: metadata`, as its host computed them from the text it has:
`{workspace: {id, kind, machine}, base, files: [{path, base, blob, hunks, symbols}], content: "metadata", format}`
(`format`: the log format its host wrote it in, below: a state is kept, and read, apart from the log).
`files` is a host-supplied state ([hooks.md](hooks.md) §12, §11 item 6): each file that differs from `base`, its blob
ids and hunks, cumulative; `symbols` (when the file is in a language mascc parses): `changed` (the base's definitions
whose signature it changed or that it removed: `{qualname, name, kind, change: "changed"|"removed", lines}`), `touched`
(the definitions of its version that its changed lines touch: `{qualname, kind, lines, facets}`) and `uses` (the names
its changed lines call). Logged by the sync for each open attached work under `metadata` whose published state moved
since its last report. Applying it keeps the state as the work's (`host-state/<workspace id>.json`, store.md §7.4).

### Applying (built)

Entries of one host are applied in its order, each once: an entry at or below the last applied of its host is
skipped; one after a gap stops the apply (the missing entries come first). A store never applies its own host's log.
A batch of a newer log format than the build reads stops its host's log there; an entry of a kind it doesn't know is
skipped (§3 "Versions").
An entry of a host that no longer continues its work is stale and changes nothing (§2 "A work's current host"); one
that takes the work over moves it to its host first.

- `txn`: the work is found by its global id (or as the work this store made for it from its host's hook entry before
  the id came), made if new, its workspace recorded (this store's repository), brought to its state then (branch,
  task key, status), and the event recorded as its host recorded it. Then what it means here, as on one machine: an
  `abort` or `expire` warns the readers of its unlanded changes and withdraws its undelivered warnings to others
  (`lease::reader_notices`); a `commit` tells this store's open works what the new target means for them
  (`land::notify_others`), for the works whose workspaces this store can reach.
- `state`: kept as the work's state here (its `host-state/<workspace id>.json`), so its analyses read the work through
  it, as a work with no directory (§11 item 6).
- `hook`: through `hook::apply_forwarded`, at the entry's time: the session, the call and its accesses recorded, the
  live analyses run and their warnings queued for every work concerned, as one machine would; then the warnings its
  host showed (`shown`) marked delivered here. What its host decides for its own work is not decided again here
  (the automatic sync, the on-done landing).

### Batches

A batch is the file `events.jsonl`: a header line, then one entry per line, in order:

```
{"format":"mascc-log/1","host":"ha","from":1,"to":7,"hlc":117644470876225536,"entries":7}
{"host":"ha","seq":1,"hlc":117644470876160000,"ts":1795682221000,"kind":"txn","work":"ha:1","body":{"event":"begin",…}}
…
```

`mascc sync export [--host <h>] [--since <seq>] [--out <file>]` writes this host's log (or the entries of `<h>` this
store has) after `--since`; `mascc sync apply <batch>…` applies other hosts' batches ([cli.md](cli.md#mascc-sync)).
A batch of one host has no gap; its header's `entries` is its number of entries (a batch cut short is refused).
On the git backend a batch is a commit of `refs/mascc/hosts/<host>/log` (§4).

*Tests:* `distributed.rs` `two_hosts_exchange_logs_and_each_store_says_what_one_machine_says` (two hosts, two state
directories on one repository; each applies the other's log; each store has the works, accesses and warnings, with
their deliveries, that one machine has after the same steps), `an_abort_on_one_host_reaches_the_other_and_only_the_log_changes_a_foreign_work`, `a_landing_on_one_host_reaches_the_other_and_tells_its_works`,
`a_batch_is_applied_in_order_and_never_to_its_own_host`; mascc-stig-store `tests.rs` (the migration, the clock, the
work entries).

### Versions (built)

Hosts sharing a remote run different mascc releases. Two version numbers say what a release reads and writes, and
they are separate:

- the **store's schema version** (`PRAGMA user_version`, [store.md](store.md) §3; `mascc version`'s `store_schema`):
  the local SQLite store's tables. It is the host's own business: it never leaves the host. A store of a newer schema
  than the build is refused: every command exits 1 with `the mascc store <path> has schema version <n>, newer than
  this build's <m>: it was written by a newer mascc; use that version`, and a hook logs that and records nothing
  (conformance `store.rs` `a_store_written_by_a_newer_schema_is_refused`). An older store is migrated when opened.
- the **log format** (contract; `mascc version`'s `log_format`, `mascc-log/<n>`): what the hosts exchange. Every
  batch's header carries it (`"format": "mascc-log/<n>"`), and so does every `state` entry's body (`format`: `<n>`).
  Today's format is **1**.

**The rule** (MUST, for every change to what a batch or an entry holds): a change a reader of the previous format
reads correctly keeps the format; anything such a reader would misread bumps it. Additive changes keep it: a new
optional field (a reader ignores a field it doesn't know, and a field's absence must mean what it meant before), and
a **new entry kind a reader may skip** (what the new kind says is lost on that reader, and nothing else it applies
depends on it). A bump: a field that changes meaning, type or unit, a field a reader must now understand, an entry
kind a reader must not skip, an entry that changes what an older kind means. A store's schema may change without the
log's format changing, and the other way round.

**Reading** (built):

- A batch whose format is newer than the build reads (its header's, or a `state` entry's in it) is not applied, not
  even in part, and nothing after it is skipped to: the apply of that host's log **stops at that batch**. The other
  hosts' logs are applied, and this host's own is pushed, as usual. `mascc sync --once` says it once per host, on
  stderr, `mascc sync: host <id> writes log format <n>; this mascc reads up to <m>: upgrade` (`--json`: `newerLogs:
  [{host, format, reads, from}]`, `from` the batch's first entry), and exits 1; the daemon says it when the log
  stops, not at every exchange after. `mascc status` says it (`host <id> writes log format <n>; this mascc reads up
  to <m>: upgrade`; `--json`: `newerLogs`) until a build that reads the format is run: the store keeps the last
  exchange's word (`meta` `log-newer:<host>`). After the upgrade, the next exchange applies that host's log from the
  batch it stopped at, as if it had never stopped.
- An entry of a kind the build doesn't know, in a batch of a format it reads, is **skipped and counted**: recorded as
  applied in its host's order (the log goes on past it; an export of that host's entries still has it), nothing else
  done (`unknown` in the apply's report).
- `mascc sync apply` of a batch file of a newer format fails (exit 1) with the same sentence, nothing of it applied.
- A build writes its own format; a host of a newer release reads every older format it has not dropped (a release
  that drops one says so in its changelog). Today every build reads format 1.

`MASCC_TEST_LOG_FORMAT=<n>` (tests only, no stability promise beyond the conformance suite): the process writes its
batches and `state` entries as format `<n>` and reads up to it, as a release of that format would.

*Tests:* conformance `log_format.rs` `a_batch_of_a_newer_log_format_stops_its_host_s_log_until_the_reader_is_upgraded`
(three hosts; the stop, the message once, the other host's log applied and the own pushed, `status`, the resume
after the upgrade), `an_entry_of_an_unknown_kind_is_skipped_and_counted_and_a_newer_batch_file_is_refused`;
mascc-stig-hooks `log::tests`. Golden traces: their replay takes `schema_version`, `store_schema` and `log_format`
values as `<version>` (crates/conformance/src/trace.rs), so a bump breaks no trace.

**What a batch file does not carry**: another host's workspace content (the git backend carries it: §4's wip refs). A
warning about another host's work names its lines, not its code: no quoted hunks, no symbol judgement beyond what the
accesses say, and no peek recorded for what a warning would have shown (`peek` rows). Nor are the sizes of what a
hook printed (`detail_json.delivered`) logged.

## 4. Layout on the git server

All under `refs/mascc/`, which a normal clone doesn't fetch (mirrors and `clone --mirror` do copy it). Normal exchange creates, fast-forwards or deletes owned refs. Explicit log maintenance (§8) uses a lease.

| Ref | Writer | What | State |
|---|---|---|---|
| `refs/mascc/hosts/<host>/log` | that host | commits, each a batch of events: a tree with one file, `events.jsonl` (§3 "Batches"); parent = the previous batch. Subject `mascc log <host> to <seq> (<n> entries)`; trailers `Mascc-Host`, `Mascc-Store` (the store that wrote it), `Mascc-From`, `Mascc-To`, `Mascc-Hlc` (the host's clock when it pushed, ticked to its wall time then: every later entry of the host has a later clock; a host that applied the log up to that batch keeps it as `meta` `host_clock:<host>`, "Two works of one task"). Author and committer `mascc <mascc@localhost>`, dated when it was made: **the heartbeat** (an empty batch, `<n>` 0, when nothing is new and the last batch is older than `sync.idle_interval`) | **built** |
| `refs/mascc/wip/<workspace id>` | the work's current host | in-progress content: a commit whose first parent is the work-in-progress commit (store.md §7.1's format: the state, its parent the base) and whose second is the ref's previous commit, so each update is a fast-forward. Trailers `Mascc-Host`, `Mascc-Store`. Deleted by its host once the work is over. None for a work under `sync.content: metadata` (§7): one it had is deleted | **built** (attached works) |
| `refs/mascc/hosts/<host>/snapshot/<seq>` | that host | compaction: the host's state as of entry `<seq>`; its log continues from there in a new ref, never rewritten | *(planned: compaction-liveness)* |
| `refs/mascc/locks/<hash of path>` | any host, CAS | holder (host, work, session), lease expiry; updated with `--force-with-lease` | *(planned: cas-locks)* |
| `refs/mascc/reservations/<task>` | any host, CAS | as the store's reservation, with expiry | *(planned: cas-locks)* |
| target branch | landing host, CAS | the landing itself (existing: `--force-with-lease`) | *(planned: distributed-landing)* |

There is no `alive` ref (review R14): the log's commits are the heartbeat.

**The refs a host fetches** (contract: a host that fetches for mascc, for `--refs-in`, fetches exactly these):

```
+refs/mascc/hosts/*:refs/mascc/hosts/*
+refs/mascc/wip/*:refs/mascc/wip/*
```

and, optionally, the remote's branches (`+refs/heads/*:refs/heads/*`), which `--refs-out` bundles then never carry
(§5 "Transports"). A git directory given as `--refs-in` has them already.

## 5. The sync

### The store's object database (built)

A store has its own bare git repository, `<state dir>/objects.git` (made at the first sync; under `MASCC_STORE` when
the store is first opened). Every object the sync makes or fetches lives there: log batches, wip commits, the other
hosts' refs. Its refs under `refs/mascc/hosts/` and `refs/mascc/wip/` are **the remote's as last seen**: a fetch, a
push that succeeded, a `--refs-in`, or the host's `--ack` of a `--refs-out` move them; nothing else does. The
work-in-progress commits of this host's attached works, and their bases' history, are copied in from the repository
they were published in when they are exported, so purging a host's repositories loses nothing the sync needs. Readers
on this host find another host's attached work's content there (the first parent of `refs/mascc/wip/<id>`), so its
quoted hunks and symbol judgement are exact.

### One exchange (built)

`mascc sync --once` ([cli.md](cli.md#mascc-sync)) does one exchange, under the store's exclusive lock
(`<state dir>/sync.lock`; a second caller exits at once with **75**, busy, and says so):

1. **Fetch** the refs above into the store's object database, by the transport (below).
2. **Check** that the store owns its host's log on the remote (its commits' `Mascc-Store`), and that
   `$MASCC_MACHINE`, when set, is the store's host.
3. **Apply** each other host's new batches: its log's commits after the last entry this store applied (by their
   subject's `to`), oldest first, each through §3's apply. Each entry is applied in a store transaction of its own,
   so a hook waits behind one entry at most, never behind a whole apply (review R8). The apply's notification pass
   queues the warnings for this host's sessions; they are delivered at their next hook (mid-turn: the next tool call).
   A host whose batch fails is reported (`errors`, exit 1); the others are applied.
4. **Push**, in one push: this host's log after the remote's last batch, as a new batch on it (or the heartbeat); for
   each open work of this host in an attached workspace whose published state is not the remote's yet, a new commit
   on its wip ref; a delete of each wip ref of this host whose work is over. When there is nothing to push, nothing is
   pushed.

**The remote's identity** (built, review R3). A store is one remote's: `store.json` in its state directory records
`{remoteId, host}` at the first sync (or at setup with a shared store), and every later one must match. The identity
is `--remote-id <id>`, else `MASCC_REMOTE_ID`, else derived from the remote's URL (`sync.remote`: host and path,
without user, scheme, port 22 or 443, a trailing `/` or `.git`; a local path's real path). mascc never makes one up: a
repository with no remote (a bare repository filled from a bundle) and no explicit id is an error.

**`mascc sync remote-id <url>`** (built, M8) prints the identity mascc derives from a URL or a path, so a host can set
`MASCC_REMOTE_ID` to exactly what mascc would derive (or check that two forms of one remote agree).

**When** (built). The daemon (`mascc sync` without `--once`) runs an exchange every `sync.interval` (default 2 s), and
backs off to `sync.idle_interval` (default 10 s) after an exchange that applied and pushed nothing new; it is optional,
for people without a host. When the policy's `sync.transport` is `git` or `command`, the end of a turn or session
(the hook's `Stop`, `SubagentStop`, `SessionEnd`), a `prepare` and a `land` push at once and wait (a push only, no
apply; when the remote refuses it because the store's database was behind, one fetch and one retry), whatever the
interval; another sync holding the lock past 2 s pushes it instead. Errors there are logged, never raised. A host
using `sync --once` sets its own cadence: **hosts that mint a credential per operation should sync at turn end plus a
slow timer (30–60 s)** (review R15); 2 s is the default for the git transport with standing credentials.

**Hooks never sync on their own** (built, M6). With no sync transport configured (`sync.transport: off`, the default:
a host's program runs `mascc sync --once`, or nothing does), a hook never pushes, fetches or waits for the sync: not at
a turn's or a session's end, not while another sync holds the store's lock. Only `sync.transport: git` or `command`
makes the end of a turn (and a `prepare`, a `land`) push at once, waiting up to 2 s for the lock.

### Transports (built)

- **`git`** (the default of `mascc sync`): `git fetch` / `git push` from the store's object database to the remote's
  URL (`sync.remote`: a remote's name of the repository, its `remote.<name>.url`, or a URL), with git's own
  credentials (global helpers, an ssh agent; not the repository's local credential configuration).
- **`command`** (`sync.transport: command` with `sync.command`, or `--command`): the host's program, run through
  `sh -c` once per fetch and once per push as `<command> fetch <objects dir> <refspec>…` and `<command> push <objects
  dir> <refspec>…`, in the objects directory with `GIT_DIR` set to it. It moves the refs with its own credential (for
  example `git --git-dir "$2" "$1" <url with a minted token> <refspecs>`); mascc runs no credential helper. Exit 0 is
  success; its stderr is the error.
- **The host's own refs** (`--refs-in`, `--refs-out`): no network (review R7).
  - `--refs-in <bundle|dir|git dir>`: the remote's refs as the host fetched them (the refspecs above): a git bundle (its
    refs are the remote's); a directory with one (`*.bundle`, optional) and `refs.json`, `[{"ref", "value"}…]`; or a
    **git directory** (built, M4), bare or a checkout's, whose `refs/mascc/*` mirror the remote's (for example the
    host's own bare repository, into which it fetched the refspecs above): mascc fetches from it locally. The
    database's `refs/mascc/hosts/` and `refs/mascc/wip/` become exactly those.
  - **What an export never carries** (built, M4): the remote's branches. The `refs/heads/*` among the refs-in (a git
    directory's own branches, or those a bundle or `refs.json` lists, when the store has their commits) are kept as the
    remote's branch tips (`refs/mascc-have/heads/*` in the store's database; a refs-in with none keeps the last ones),
    and the host may name more with `--have <commit>[,…]` (with `--refs-out`). `push.bundle`'s prerequisites exclude
    them and everything reachable from them, as well as the refs' `old` values: a work in progress on a new base never
    carries the base's history, only the work's own objects (the remote has the rest, so it takes the bundle). A
    `--have` the store lacks is ignored (nothing the bundle would carry reaches it).
  - `--refs-out <dir>`: what to push: `push.bundle` (the objects the remote lacks, under the refs' own names; absent
    when there are only deletes) and `refs.json`, `[{"ref", "old", "new"}…]` (`old`: the remote's value as last seen,
    for the host's lease or fast-forward check, null when absent; `new` null: delete). Each file is written whole and
    renamed into place, `refs.json` last: a `refs.json` there means a complete export.
  - **Nothing counts as published until confirmed**: by `mascc sync --once --ack <dir>` (the host pushed it: each ref
    still at its `old` takes its `new`), or by a later `--refs-in` that shows the new values. Until then the next export
    is built again from the last confirmed values, with every entry since: there is never a second export on an
    unacknowledged one. A killed or failed push is simply exported again; a SIGKILL at any point leaves the store
    consistent (it adds objects, and refs move only by a confirmation).

### A store shared by several repositories (built)

One host may keep many local repositories for one remote (SuperTag: a bare repository per (workspace, base)). They
share one store and sync as one host:

- `MASCC_STORE=<dir>`: every repository a process resolves uses the store at `<dir>`. Or `mascc setup --store <dir>`
  in a repository: its state directory under `$MASCC_HOME/repos` becomes a link to `<dir>`. `workspace attach --repo`
  accepts any of them.
- The store works beside a **bare repository** (its directory is its git dir and its "workspace root": mascc runs git
  there).
- **No writes into the repository** under `MASCC_STORE` (review R4): no config, no hooks, no refs, no objects. Setup
  only makes the store (as `--no-hooks`); every git command mascc runs gets the store's object database as its object
  directory and the repository's objects as an alternate, so what mascc makes (an attached work's published state and
  its kept pack, a landing check's merges) goes into the store.
- A repository of another remote is refused, at setup and at sync (`store.json`).
- **The store is made at its first use** (built, M5): `MASCC_STORE` needs no `mascc setup`. The first command that
  records (`workspace attach`, a hook, `sync --once`, the daemon, `sync adopt`) makes it, exactly as setup makes it:
  its directory and any missing parents, its object database, its database with its host (`$MASCC_MACHINE`, else
  `local`), and `store.json` with its remote identity (`MASCC_REMOTE_ID`, else the URL of the repository's
  `sync.remote`; with neither, nothing is made, and an attach says so, exit 2; a hook logs it). Whatever the command's
  directory (the bare repository, `/`). Two processes making one store at once make one store (`<store>/store.lock`).
  Nothing is written into the repository or into `$HOME`. `mascc setup` stays valid (and idempotent) but is never
  required.
- **`MASCC_MACHINE` must be set on every call that may make the store, hooks included**: the store's host is the
  `$MASCC_MACHINE` of the process that made it. A store made by a process without it is host `local`'s; a sync with
  `MASCC_MACHINE` set then fails and says what happened (`MASCC_MACHINE=<m> but this store was made as host local (it
  was made at its first use by `<command>` at <time>, without MASCC_MACHINE): set MASCC_MACHINE on every call that may
  make the store, hooks included. To make this store host <m>'s: `mascc sync rehost --to <m>``).

### A landing whose commit is not here (built)

A host that lands by itself (`sync.landing: host`, §11 item 7) may land a work on the remote, from a checkout of its
own, so that the commit never reaches the repository its store reads (M3). `mascc land --record <commit> --task <key>
--target <branch>` records it all the same, by the commit's full id:

- the work is closed at once, as landed in that commit: its `commit_rec` row (with no `target_tip` yet), its `commit`
  event (logged, so other hosts learn it from the log as for any landing), its task's reservation released, its
  attachment closed;
- what the landing means for the other works (its first parent as the target's tip then, and the warnings that it
  landed over their lines, as `land --record` gives them for a commit it has) waits for the commit's objects: it is
  worked out by the first `mascc sync` exchange (or `land --record`) after they arrive, in the repository (a fetch of
  the target) or in the store's object database (a `--refs-in` that carries the branch), once (`resolvedLandings` in
  the sync's report; the pending landings are `meta` rows `landing_pending:<txn id>`);
- the host need not move any ref of the repository: the landing is judged with the repository's objects and the
  store's (`objects.git`, read as alternates; nothing is written into the repository), and with the target's tip the
  newer of the repository's branch and the store's have of it (`refs/mascc-have/heads/<branch>`, the remote's branch
  as the last `--refs-in` showed it): the have when it descends from the repository's branch (or the repository has
  none), else the repository's. A `land --record` of a commit only the store has is worked out at once (not pending);
- on another host, the work's `commit` entry (its detail carries `landed`, and `tip` and `target_tip` as any
  landing's) tells that host's open works what the landing changed, judged the same way; when the commit is not there
  yet (the log arrived without the remote's branch), the landing is pending there too, and worked out by the first
  exchange after it arrives;
- without `--target`, a commit the repository lacks is still refused (exit 2): mascc would not know which branch it
  landed on.

### Adopting a host's log (built)

A host that lost its store (an ephemeral disk) and made a new one under the same host id finds its log on the remote
written by another store: its sync is refused (`the remote's log of host <h> was written by another store …`), and the
message names `mascc sync adopt --force` (M7). Adopting continues that log; it fetches the remote's refs by the
transport (or reads `--refs-in`) and then, in one store transaction:

- this store's own log entries are renumbered to follow the remote's last entry, and their clocks (and the store's)
  moved past the remote's, so the next `sync --once` is a fast-forward of the log;
- its works are numbered after the highest work id of the host on the remote (`meta.host_id_floor`: a work's global id
  is `<host>:<id + floor>`, new works too), so no global id names two works;
- the old store's works that its log leaves open (and this host continuing them) are ended: an `abort` entry each,
  reason `adopted`, so other hosts stop counting them as open (their readers are warned as for any abort); their
  work-in-progress refs are deleted by the next push (they are this host's, and no longer open);
- the old store's id is recorded (`meta.adopted_stores`): its commits on the log count as this store's.

**What is lost**: the events the old store recorded and never pushed (they are in no log another host can read), and
the old store's open works (ended, not continued: a task attached again here begins a new work). `--force` is required
for that reason. Adopting a log that is this store's already does nothing.

### Warnings delivered on other hosts (built)

Every `hook` entry carries what its event delivered (`shown`, §3), and a store that applies it marks those warnings
delivered here too. `mascc findings --all --hosts` (M9, [cli.md](cli.md#mascc-findings)) also lists them:
`deliveredElsewhere`, one object per delivery on another host (the host, its session, when, the two works, and the
warning object with the id it has on every host, when this store has the warning). Without `--hosts` the feed stays
this store's queue.

*Tests:* conformance `distributed_sync.rs`:
`two_hosts_sync_through_one_remote_and_each_agent_is_warned_mid_turn_with_the_same_id` (two hosts as two state
directories, each with a bare repository of one bare remote and an attached work: each `sync --once` pushes and
applies; a same-line clash is told to each agent at its next step, mid-turn, with the same id queued on both hosts),
`several_bare_repositories_share_one_store_sync_as_one_host_and_are_never_written` (with the identity and
`MASCC_MACHINE` errors, and `rehost`), `the_command_transport_runs_the_host_s_program_and_a_turn_end_pushes_at_once`,
`refs_out_and_refs_in_leave_the_network_to_the_host`, `a_second_sync_of_one_store_is_busy`,
`the_daemon_exchanges_every_interval`; conformance `distributed_host.rs` (what a host system needs, M3–M9):
`land_record_of_a_commit_the_store_lacks_closes_the_work_and_its_effects_follow_the_objects` (M3),
`refs_in_may_be_a_git_directory_and_push_bundle_never_carries_the_remote_s_history` (M4: a 400 KB base stays out of
a bundle under 32 KB, which the remote takes; a non-bare mirror as `--refs-in`; `--have`),
`mascc_store_is_made_at_first_use_and_nothing_is_written_into_the_repository_or_home` (M5: attach with cwd the bare
repository and `/`, sync and a hook as first calls, two racing attaches, no remote, a store made as `local`),
`hooks_never_push_fetch_or_wait_when_no_sync_transport_is_configured` (M6),
`sync_adopt_lets_a_new_store_continue_its_host_s_log` (M7), `sync_remote_id_prints_the_normalised_remote_identity`
(M8), `findings_all_hosts_lists_the_warnings_delivered_on_other_hosts` (M9).

**Not yet** (spec/gaps.md): wip commits of works in `git-worktree` and `clone` workspaces (their content does not
travel; attached works' does); `sync.namespace`; the repository's local credential configuration for the `git`
transport; a hook run by `mascc serve` does not push at the end of a turn (the daemon does, within an interval).

## 6. What each operation guarantees

| Operation | One machine | git backend |
|---|---|---|
| warnings between hosts | at the next hook | at the next hook after the other's push and our pull (≈ 2 × interval) |
| warnings on one host | at the next hook | unchanged |
| write locks | exact | CAS on the lock ref, taken in the background: the hook never waits on the network and answers from the last pull. Two hosts can both write in the window (about one interval); the loser is told at its next hook. The same contract as joined clones (`lease.unreachable`). `sync.locks: exact` makes a write under a `deny`/`ask` rule wait for its CAS push; `sync.locks: off` gives awareness only. |
| landing | serialised by the store | serialised by the CAS on the target. The landing host pulls first, then checks against everything pushed before the pull. |
| delivery once | exact | delivery is local to the recipient's host, so exact |

**The landing check's gap, and why it is safe.** Host A's check can miss host B's events that B hasn't pushed yet,
so A may land over a read of B's that it couldn't see. B's own landing check later sees A's landing over that read
and rejects or warns. So no broken pair lands: the catch moves to the second landing, where mascc catches it on one
machine too. The landing claim is atomic either way.

## 7. Content policy (built)

What of a work leaves its host.

- **`full`**, the default: the log as recorded, and the work-in-progress commits (§4), so other hosts judge the work
  from its text: quoted hunks, symbol judgement and landing checks of another host's work are exact.
- **`metadata`**: **no file content leaves the host** (review R1). For operators who allow no file contents on the git
  server (SuperTag). No work-in-progress commit is pushed for the work (one it had is deleted), and its entries are
  reduced at export (below). Instead its host logs a **`state` entry** (§3) whenever the work's published state moves:
  its files' blob ids and hunks against its base, and the **symbol lists** it computes from the text it has (the
  definitions whose signature it changed or that it removed, the definitions its changed lines touch, the names they
  call).

**The host decides, per work** (review R2). A work's policy is recorded when it is made, in the store (`txn.content`,
store.md §4, v18):

- `mascc workspace attach --content metadata` (or `MASCC_SYNC_CONTENT=metadata` in the attaching process) records it
  for the task's workspace (`meta` `content:<workspace id>`), and the work takes it when it begins (at its first hook
  event, whatever that process's environment);
- a work begun by a hook whose process has `MASCC_SYNC_CONTENT=metadata` is `metadata`;
- an export applies the strictest of the work's, the exporting process's (`mascc sync --content`,
  `MASCC_SYNC_CONTENT`) and the repository's policy (`sync.content`, [policy.md](policy.md)).

**Nothing loosens a `metadata`**: a repository's policy file can only tighten what the host chose (its `full` raises
nothing; across its layers one `metadata` wins), a later attach with `--content full` keeps the work `metadata`, and a
sync's `--content full` sends a `metadata` work reduced. One store and one log can so serve works with different
policies. A value other than `full` or `metadata` is an error for `attach` and `sync`; a repository policy that can't be
read makes the sync fail (it decides what may leave the host).

**What a `metadata` entry carries** (the reduction, crates/stig/hooks `content.rs`; every entry's body is marked
`"content": "metadata"`):

| Entry | Kept | Dropped |
|---|---|---|
| `hook` payload (`input`) | `hook_event_name`, `session_id`, `agent_id`, `agent_type`, `tool_name`, `tool_use_id`, `cwd`, `model`, `duration_ms`, `worktree_path`, `turn_id`, `prompt_id`, `source`, `permission_mode`, `stop_hook_active`, the generic hook's `mascc_harness`, `mascc_state` (blob ids and hunks), `mascc_version`; `tool_input`'s `file_path`, `path`, `paths`, `notebook_path`, `offset`, `limit`, `cell_id`, `edit_mode`, `replace_all`, `run_in_background`; `tool_calls`' `tool_use_id`, `tool_name` and reduced `tool_input` | everything else: `tool_response`, a prompt, a message, a command, the text an edit or a write gives, a search's pattern; a failed call's `error` becomes `withheld (sync.content: metadata)` |
| `hook` `capture.preState` | the files' paths, existence, blob ids and line counts, edit ranges, watched and dirty paths | `texts` (pre-images) |
| `hook` `capture.accesses` | mode, resource, line ranges, blob ids (`version_before`, `version_after`), `detail`'s scalars `via`, `created`, `binary`, `ranges`, `source`, `approx`, `opaque`, `traced`, `background`, `kind`, `op`, `cell_id`, `edit_mode`, `deleted`, `precision` | a search's access (its pattern and matches), a command, the text written, any other `detail` |
| `txn` `detail` | the scalars `target`, `landed`, `base`, `head`, `base_commit`, `from`, `to`, `via`, `explicit`, `until`, `lease_expires_at`, `idle_ms`, `after_ms`, `auto`, `by`, `origin`, `fromBase`, `branch`, `commit`, `callId`, `reason` | any other field (findings, diffs, messages) |
| `state` | paths, blob ids, hunks, symbol names, kinds and lines | (never has text) |

Paths, line ranges, blob ids, branch names and symbol **names** do leave the host: they are what the other hosts judge
by. The store keeps what it recorded; the reduction is at export, by every transport and by `mascc sync export`.
Under either policy the paths are relative and no machine-local identifier is left (below): the table's `cwd`,
`worktree_path` and tool input paths are relative to the work's root, an access outside it is not there, and no entry
has a `transcript_path`, a `locator`, a `detail.dir` or a `detail.pid`.

**Machine-local identifiers** (crates/stig/hooks `local_ids.rs`; review M10). Anyone who can fetch `refs/mascc/*` reads
the log (a public repository), so under **both** policies an exported entry names files, lines and symbols, never where
they are on its host's disk, who is logged in there, or which process did it. At export, after the policy's
reduction, by every transport and by `mascc sync export` (the store keeps what it recorded):

| What | In the store | Exported |
|---|---|---|
| a hook payload's `cwd`, `worktree_path`; a tool input's `file_path`, `path`, `paths`, `notebook_path` (of the call and of each call of a batch) | absolute, as the harness gave them | relative to the **work's root** (its workspace's directory, else the repository's root; the root itself is `.`); a path outside the root is not published (the field, or the element of `paths`, is dropped) |
| a hook payload's `transcript_path` (any `*transcript_path`) | as given | dropped |
| `capture.preState` `files[].abs`, `texts`' keys, `watched` | absolute | relative to the root; a file outside it dropped |
| `capture.accesses` | an `external` resource has an absolute path; a traced access's `detail.pid` | an access to a file outside the root (`external`, or any absolute path) dropped; `pid` dropped |
| a workspace's `locator` (`hook` and `state` entries' `workspace`, `txn` entries' `work.workspace`) | its directory on its host | dropped: another host knows the workspace by its id, kind, machine and name, and records an empty locator |
| a workspace's `user` | the user a TCP token or a gateway's sandbox names (`mascc serve`, [grpc.md](grpc.md) "Identity"), else null | as stored: never the login name (`USER`, `LOGNAME`) of the host's process, which is not stored |
| a `txn` entry's `detail` | `dir` (an attach's directory), `from` (the directory attached before) | `dir` dropped; any other absolute path in it relative to the root, else dropped |
| every other string (`full`: a command, a tool's output, a prompt, a message, a finding) | as recorded | this host's directories replaced where they appear as whole directories: the work's root by the relative path, another workspace of this host by `<ws-…>`, the repository's root by `<repo>`, its git directory by `<git-dir>`, the store by `<store>`, mascc's home by `<mascc-home>`, the home directory (`HOME`) by `~`, each also in its resolved form (`/var` and `/private/var`) |

The rest carries none: the **host** id is the store's `meta.host` (`MASCC_MACHINE` of the process that made the
store, else `local`, §2), never the machine's hostname; the **store id** (`Mascc-Store`) is a hash; batch and
work-in-progress commits are by `mascc <mascc@localhost>` with the trailers `Mascc-Host`, `Mascc-Store`, `Mascc-From`,
`Mascc-To`, `Mascc-Hlc` (the log) and `Mascc-Host`, `Mascc-Store` (wip) and their first parent's `Mascc-Head`,
`Mascc-Branch`, `Mascc-Target`, `Mascc-Status` (paths relative to the workspace, as `git status --short` gives
them); ref names are host ids and workspace ids (a hash of kind, machine and locator: no path); `refs.json` holds ref
names and object ids; `sync rehost` renames the host id only. The remote's own identity is not published. What a
host chose to publish as **content** under `full` is published as it is: a file's text in a work-in-progress commit,
and a login name or a path the agent typed or a tool printed that is not one of the directories above (a login is not
replaced in free text: a short login is a common word, and replacing it would change the code quoted).

What another host shows instead of a locator: a warning names another host's live work as `another agent (txn #<id>)`
(on one machine: `workspace <dir name>`); `workspaceName` is the workspace's `name`, else empty; a workspace of another
machine is never "gone" by its directory (whether it is there is its kind's question: an attachment of this store, a
clone's wip ref, a worktree on this machine), so nothing that applies the log needs the locator.

*Tests:* conformance `distributed_metadata.rs` `under_metadata_no_machine_local_identifier_leaves_the_host`,
`under_full_no_machine_local_identifier_leaves_the_host` (a host with a distinctive home directory, login and store:
no object on the remote, of any kind, no ref name, no `refs.json` and no `sync export` names any of them or a
workspace's absolute path; the other host's findings are those it had before); mascc-stig-hooks `local_ids.rs` unit
tests.

**What the other hosts lose**, and how their findings say so (`precision`, [hooks.md](hooks.md)):

- **Quoted hunks**: never; a warning about the work names its lines.
- **Line judgement is exact**: a `metadata` work is read through its reported state, as a work with no directory
  (§11 item 6): overlapping lines, a read before a change (by blob id), a landing over its lines, the same warning ids.
  Such findings say `precision: "lines"` (or `"file"`).
- **Symbol judgement is by the lists**: a change the work's host reported in `changed` is a write skew for another work
  whose changed lines use the symbol (incoming), and the names in `uses` for one whose own change of a signature they
  call (the reverse); judged from names, not from code, so the use's compatibility with the new signature is not
  judged: severity `medium`, `precision: "names"`, and the message says `as its host reports it`. Never `"symbol"`
  about text that is not on the machine. Beyond the lists (a return's new shape, a type's new members, quoted
  definitions) there is no judgement.
- **Landing checks of another host's work**: none. A host lands only its own `metadata` work: `land` and `land
  --record` of another host's `metadata` work are refused ([cli.md](cli.md#mascc-land)).

*Tests:* conformance `distributed_metadata.rs`:
`under_metadata_no_file_content_leaves_the_host_and_the_other_host_judges_by_lines` (every object on the remote, of
every kind, is read: none holds a string only the work's files, tool calls, commands, outputs, searches or prompts had,
and none is a new version of its files; no wip ref; the other host warns by lines, mid-turn, and keeps no text),
`the_host_decides_the_content_policy_and_a_policy_file_only_tightens_it`,
`a_reported_symbol_list_tells_another_host_of_a_signature_change`; mascc-stig-hooks `content.rs` unit tests (the
reduction).

## 8. Liveness, upkeep and footprint

- **Liveness (planned).** A host whose log hasn't moved for `sync.host_timeout` (default 2 min) is down: its locks and
  reservations can be taken over (they carry their expiry); its works count as paused, not abandoned, until
  `lease.abandon_attached_after` or their explicit end.
- **Lossless compaction.** `mascc sync compact` packs this host’s SQLite payloads in bounded transactions. Sequence numbers, clocks and revisions stay intact. Imported entries remain available to historical warning queries. No events expire.
- **Git checkpoints.** With `--remote origin`, the same command also reads the already published batches since the last checkpoint, verifies their host, format, count and sequence, then combines them into ordinary `mascc-log/1` batches. Each segment ends at a batch boundary after approximately 4 MiB or at the tip. An input batch can be larger. The last previous checkpoint remains the parent of the first new segment. A first checkpoint starts a new root. The writer keeps each event line as published, including content reductions. It replaces only its own log ref with an explicit lease on the fetched tip and only if fewer commits result. A server that disallows the update can refuse it.
- **Recovery.** Readers fetch the replacement log through the usual refspec and skip event sequences already applied. A fresh reader starts at the first segment. The log still grows with unique events. State-only snapshots, automatic scheduling and retention limits remain planned. See the [operator procedure](../docs/operations.md#compact-a-host-log).

**Footprint on the shared server:**

| What | How much | Cleaned up |
|---|---|---|
| refs per host | a fixed set: `hosts/<host>/log` (and, planned, its `snapshot/<seq>` refs) | by their owner only *(planned: compaction-liveness)* |
| wip refs | one per open work of the host | deleted at the work's end |
| lock and reservation refs | one per held lock or reservation | deleted at release or takeover |
| objects per interval | at most one log commit (one blob of the batch's events) and the changed wip commits (each with one commit on its ref), one push; an idle host one empty batch per `sync.idle_interval` | explicit checkpoints consolidate the log |
| batch size | one line per event; a payload's long `tool_response` strings cut to 2048 bytes | — |

Everything lives under `refs/mascc/`. A server that rejects unknown refs (rules, push protection) makes the sync fail
loudly; `sync.namespace` can move the refs. On forks, refs stay on the remote that was pushed to.

## 9. The database backend *(later)*

The same model with another transport: a `log` table keyed by `(host, seq)`; wip content still in git, or in a blob
table if the operator allows it; CAS through row versions. The local store and the sync are unchanged. A host could
also skip the local store and use Postgres directly; that needs a Postgres port of the stig store (analysis runs raw
SQLite SQL), so it is not the first step.

## 10. What becomes of what exists

- `mascc serve` with joined clones and gateways stays, for sandboxes that can reach only a gateway. Its event
  forwarding is the same log format, sent to one server.
- Branch summaries become a view of the shared state, kept for git hosts that run `branch check` without a store.
- Attached workspaces work on any host. Their events go into that host's log.

## 11. What a host like SuperTag needs

1. **One exchange per call, with no standing credential** (built, §5). `mascc sync --once` does one exchange: it
   pulls what was fetched, applies it, then pushes. With `sync.transport: command`, it runs the host's command once per
   fetch and once per push, never a credential helper. With `--refs-in <dir|bundle>` / `--refs-out <dir>`, the host
   fetches and pushes itself (then `--ack`); mascc only reads the refs it was handed and writes the refs to push. One
   exchange carries all of a host's works. The interval belongs to the host.
2. **Nothing to supervise.** Whoever calls `mascc sync --once` runs the sync: a daemon, a cron job or a host timer.
   The daemon is only a convenience for people without a host; attached-only hosts start none.
3. **Bare repositories, and several per remote** (built, §5; the store made at its first use, no setup needed: M5). The store works beside a bare repository. One host may have many
   local repositories for one remote (SuperTag's one bare repository per (Workspace, base commit)): they share one
   store and sync as one host, so the store is keyed by (remote identity, host), not by a local common dir.
   `mascc init --store <dir>` (or `MASCC_STORE`) points a repository at a shared store, and attach `--repo` accepts
   any of them.
4. **Footprint on the customer's server**: §8's table.
5. **The host decides the content policy** (built): §7.
6. **Sandboxes stay in scope** (built). A sandboxed attempt's events come from the **host-side adapter**, with paths
   relative to the sandbox's checkout; mascc never runs in the sandbox and never reads it.
   - **Attach with no directory**: `mascc workspace attach --no-dir --repo … --task … (--start | --base) …` on the host
     ([cli.md](cli.md#mascc-workspace), [store.md](store.md) §7.4); `--root <path>` names the checkout's path in the
     sandbox, for events with absolute paths.
   - **A host-supplied `state`** with each generic `post` that may have written: per path, its blob id at the base and
     now and its hunks against the base (`[oldStart, oldCount, newStart, newCount]`), cumulative (every file that
     differs from the base). It is read at capture, from one command run in the sandbox (`git diff -U0 --full-index
     <base>`, new files through a throwaway index: [hooks.md](hooks.md) §12 "A work with no directory"). A call's writes
     are what its `state` changed against the one before, line by line, with blob ids.
   - **A version id on reads**: a generic `read` may carry `versions` (the blob id read, per path); without it, a read
     in such a work is at its last `state`'s blob, else its base's.
   - **Precision**: line ranges and blob ids are exact, so everything judged by lines and versions is as with a
     directory (`ww` of the same lines, a read before it changed, a landing over the work's lines, the same warning
     ids); what needs the text is not there: no quoted code, no symbol judgement of its files (a definition is judged by
     lines, never as removed), and `mascc diff` names the changed lines (`precision: "lines"`).
   - **Into the log**: the events are recorded on the host like any other, so they are in its log (§3): a `hook` entry
     carries the `state` in its payload (`input.mascc_state`) and a read's version in its accesses. A host that applies
     the entry keeps the same state for the work (its `host-state/<workspace id>.json`), so its analyses see the same
     lines and ids, and its agents are warned of the sandboxed work as the attaching host's are.

   *Tests:* conformance `no_dir.rs` (the sandbox unreadable while mascc runs):
   `a_work_with_no_directory_is_judged_from_its_hosts_state`, `a_code_file_whose_text_is_in_the_sandbox_is_judged_by_lines`,
   `a_work_with_no_directory_without_state_and_with_bad_state`, `a_sandboxed_attempts_events_reach_another_host_through_the_log`.
7. **Awareness only, if the host wants it**: `sync.locks: off` takes no CAS locks or reservations; `sync.landing:
   host` means the host lands by itself and reports it with `land --record`, which goes into the log like any landing.
   The default for people without a host keeps locks and the landing CAS on.
8. **The same warning id on every host**: a hash of the two works' task keys (else their global ids), the kind, the
   path and the place (§2, built). Task keys stay the host's.

## 12. Decisions (2026-12-13)

- **The review by supertag-c0 (resolutions binding, 2026-12-13), as git-sync built them:** R3 an explicit remote
  identity (`--remote-id`, `MASCC_REMOTE_ID`), never one made up; R4 no writes into a repository under `MASCC_STORE`;
  R5 the store's own object database; R7 `--refs-out` as `push.bundle` + `refs.json` `{ref, old, new}`, published only
  once acknowledged; R8 an exclusive sync lock (exit 75) and entry-sized apply transactions; R10 a `MASCC_MACHINE` that
  is not the store's host is an error, `sync rehost` explicit; R14 no `alive` ref and no forced pushes during ordinary sync (the log is the
  heartbeat; wip refs are fast-forwarded); R15 turn end plus a slow timer for hosts that mint a credential per
  operation.

- **One log per host per repository.** Each interval is one push, and each host has a fixed number of refs. It matches
  "several bare repositories sync as one host". In-progress content stays per workspace (`wip/<id>`), so
  per-repository logs lose nothing.
- **`sync.interval` is configurable, default 2 s.** The end of a turn or session, a `prepare` and a `land` push at
  once, whatever the interval. An idle host backs off to `sync.idle_interval` (default 10 s) when it has nothing new to
  push, so idle hosts cost almost nothing. A host using `sync --once` sets its own cadence.
- **Locks are taken in the background by default; the hook never waits on the network.** The window is about one
  interval. A loser is told at its next hook, and the landing check still judges. This is the contract of joined
  clones (`lease.unreachable`). `sync.locks: exact` makes a write under a `deny`/`ask` rule wait for its CAS push, for
  teams that need exact locks; such writes are rare, so the round trip is paid seldom. `sync.locks: off` gives
  awareness only.
- **The log grows from the forwarded-event format** (2026-12-13, log-format): a `hook` entry is a forwarded event,
  applied through the coordinator's path for clones; a work's events are logged as `txn` entries with the work's
  state, so a work of another host is made and ended from its host's log alone, and never from this store's clock or
  its view of git.
- **A sandboxed attempt is a work with no directory** (2026-12-13, sandbox-state): its host attaches it with
  `--no-dir` and reports its files as blob ids and hunks (`state`), cumulative, so a lost or repeated report costs
  nothing (the next one says all); a call's lines are the difference between two reports. Its text never reaches mascc
  (unless its blobs are in the repository's objects): what needs text is judged by lines, and says so.
- **The content policy is the host's, per work, and is enforced at export** (2026-12-13, metadata-policy): recorded on
  the work (`txn.content`) when it is made, from its attach or its process; the repository's policy and a sync's
  `--content` can only tighten it. Entries are reduced when they leave the store, by an allowlist (what is not named as
  metadata does not leave), never in the store. A `metadata` work's content travels as a `state` entry in the log (blob
  ids, hunks, symbol lists computed by its host), not as git objects, so the remote holds no object of its text; other
  hosts judge it as a work with no directory, and by the lists, and say so (`precision`).
- **One task key is one work across hosts** (2026-12-13, task-handoff, review R9): the host that attaches a task whose
  work another host began continues that work, under its global id and in its workspace (the same workspace id), as
  its current host; the takeover is an `attach` entry with `handoff`, ordered by its hybrid logical clock; works of one
  task key never warn each other; `workspace release --task` hands a work over explicitly. A work's id never changes
  with its host, so warning ids, accesses and queues stay the same work's.
- **Two works of one task end as one** (2026-12-16, handoff-merge, review R9): two hosts that attached a task before
  either knew of the other's work: the later by (begin clock, host) joins the earlier (closed with an `abort` event
  `reason: joined`, its events and its wip ref kept), derived alike by every host from the logs, never logged; a host
  decides only once the other host's log clock passed the later work's begin (`Mascc-Hlc`, ticked at push). Only the
  host that continues a work ends it (`land --record`, `abort --task`).
- **SuperTag's requests M3–M9 (2026-12-13), as host-followups built them:** M3 `land --record` of a commit not here
  (with `--target`) closes the work at once, its effects wait for the objects; M4 `--refs-in` as a git directory, and
  bundles whose prerequisites are the remote's branches (refs-in `refs/heads/*`, `--have`); M5 the store made at its
  first use under `MASCC_STORE` (attach, hooks, sync), as setup makes it, under a lock, and a clear error for a store
  made as `local`; M6 hooks never sync without a transport (tested); M7 `sync adopt --force`; M8 `sync remote-id`; M9
  `findings --all --hosts`.
- **The store's host is fixed in the store** (`meta.host`), not read from each process's `$MASCC_MACHINE`: a store
  is one host's, and its log one sequence.
