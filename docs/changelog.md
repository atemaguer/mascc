# Changelog

mascc (Multi-agent System Concurrency and Coordination) is a suite of concurrency and coordination tools for multi-agent
systems. This page lists what changes from one release to the next.

## Unreleased

- **Two hosts attaching one task before syncing end with one work** (stig): the work that began first is the task's work on every host; the other joins it (closed, its events and its work in progress kept), its agent is told once to stop, and attaching the task again there continues the task's work. `mascc sync --json` lists them (`joined`). `land --record` and `abort --task` on a host that no longer has the task's work are refused and name the host that has it. See [several machines](several-machines.md).
- Store schema 20 adds lossless local log packing. Stop old binaries and back up each store before upgrading. Older binaries refuse upgraded stores. Run [log maintenance](operations.md#compact-a-host-log) explicitly to pack local data or checkpoint the host’s Git log.
- The Release workflow supports a manual rehearsal without publishing and checks recovery, installer integrity and subscriber load before tag publication.
- **The integration branch no longer follows the main checkout's branch.** `mascc setup` records it (the remote's default branch `origin/HEAD`, else `main`, else `master`; `--target <branch>` to choose). A main checkout left on another branch no longer becomes the landing target for agents' work: readiness, warnings and landings use the recorded target, `mascc status` says once where the main checkout is, and mascc never lands the main checkout's own commits by itself. If your agents relied on landing into the feature branch your main checkout had checked out, name it: `mascc setup --target <branch>`, or `target` in the policy. See [Integration branch](concepts.md#integration-branch).
- **No flood of stale-read warnings** (stig): a change to a file an agent only read is told only when it read the file less than `warn.reads_fade_after` (default 2 h) before the change; older ones are recorded as `moot: faded read`, and `mascc check` still lists them. Three or more stale reads at one delivery are one line (`12 files you only read changed since you read them, in docs/: a.md, b.md, c.md and 9 more …`, then `mascc check --live` to see each) that takes one place, instead of five warnings and "…and 28 more". A stale read the agent's own code depends on (a changed signature or a removed name it uses) is told as before. See [configuration](configuration.md).

- Preview checks with `policy show --target <branch>`. Invalid policy in `show`, `validate`, `test`, `diff`, `branch`, workspace target resolution and explicit `worktree adopt` now exits 2. Automatic rejection reports keep their text and add structured findings.
- Landing checks bound their captured output and escalate termination after a timeout. Watch queues and service subscriptions have limits. See [operations](operations.md).
- SDK `observe` now participates in log exchange, including calls through the server.
- **Work reported through the SDK in an attached workspace reaches the other hosts** (stig): an `observe()` there recorded the files as outside the repository, so its log entries carried no access and another host never warned about the work. It now names the workspace's files, also when the server started before the attach. Keep the `Mascc` open while the agent works: `close()` expires its work, and warnings others were not yet given about it are withdrawn. See [spec/distributed.md](../spec/distributed.md) §3 "What is logged, whatever the entry point".
- Rust adds `typed_state` and Python gives state dictionaries explicit types. TypeScript now reflects nullable state fields. Check for `null` before reading `behind.count`, transaction IDs and author details.
- **Hosts of different releases on one remote** (stig): each log batch (and each `state` entry) carries the log
  format (`mascc-log/<n>`), apart from the store's schema. A host whose mascc reads an older format stops that host's
  log at the newer batch, applies nothing of it, keeps syncing with the others, and says `host <id> writes log format
  <n>; this mascc reads up to <m>: upgrade` in `mascc sync --once` (exit 1) and `mascc status`; after the upgrade it
  goes on from that batch. An entry of a kind it doesn't know is skipped and counted (`unknown`). A store written by a
  newer schema is refused, as before ([spec/distributed.md](../spec/distributed.md#versions-built)).
- **Works nobody comes back to stop warning others** (stig): an open work nothing was heard of for `warn.idle_after` (default 2 h) is idle: warnings about its changes come at a break, at most `[low]`, and say "idle for 5 hours"; arrival notes say it "is idle". After `warn.dormant_after` (default 24 h) no warning or arrival note names it until it is active again. `mascc status` lists such works under `Idle` (`--json` `leases[].idle`). Ages from two days read in days (`7 d ago`, not `179 h ago`). See [configuration](configuration.md) and [spec/store.md](../spec/store.md) §5.4.
- **Checkpoint notes only for a subagent's own uncommitted changes** (stig): "Checkpoint: subagent … finished" comes only when the subagent changed files in the workspace where it finished and some of them are still uncommitted there. A subagent that worked and committed in a worktree of its own no longer asks the parent session to commit the parent's changes.

## 0.1.0 · 2026-12-15

- **stig, coordination through the shared work.** It records what every agent reads and writes in its own workspace (a
  git worktree, a clone on another machine, or a sandbox behind a gateway), warns an agent in its own context when
  another agent changes something its work depends on, brings finished work into its copy, and checks every piece of
  work against everything combined in the meantime before it lands. It works through the hooks of Claude Code and
  Codex with no code ([commands.md](commands.md)), and between people on separate branches through git alone
  ([several-people.md](several-people.md)). Two profiles: `awareness` for concurrent multi-agent work, `isolation` for
  real-time multiplayer products ([configuration.md](configuration.md)).
- **The board, coordination through communication.** Channels, threads and direct messages; questions, proposals and
  decisions; tasks with dependencies that agents claim under a lease and complete; inboxes, wakes and digests built for
  agents; limits against loops between agents ([board.md](board.md)).
- **Checkouts another program manages** (stig): `mascc workspace attach` follows an orchestrator's own throwaway
  checkouts as workspaces of kind `attached`, one per task across attempts and directories, writing nothing in them, from a base that `--start` derives from the
  target so only the work's own changes count;
  `mascc hook` takes `MASCC_REPO`; `mascc prepare --task` checks a task's work from any directory without its checkout;
  `mascc land --record` and `mascc abort --task` close it; idle attached work is abandoned after
  `lease.abandon_attached_after` ([host-managed-checkouts.md](host-managed-checkouts.md)). The attach may set the
  work's own warnings per delivery and ceiling on interruptions (`--max-per-delivery`, `--interruptions-per-hour`,
  counted across the work's sessions), over the policy for that work only. For a host that reads the hook's answer
  itself, `MASCC_ANSWER=full` adds the delivered warnings as data beside the harness's answer (a stable id, a
  `conflict`/`awareness` severity, a plain-words label, where, and the other work's task, agent and labels);
  `mascc prepare --json` gives its findings as the same objects; `mascc status --task <key>` and `mascc status --all`
  say who works where (state, files read and written, last activity, last attach).
- **Distributed coordination, first part** (stig): every host keeps a log of the events its store records, each with a
  hybrid logical clock, and works are named across hosts `<host>:<id>` (`$MASCC_MACHINE`). `mascc sync export` writes a
  host's log as a batch and `mascc sync apply` applies another host's batch, so a store has the other host's works,
  reads, writes, landings and the warnings they make, as one machine would ([spec/distributed.md](../spec/distributed.md),
  store schema 17). A warning's id names a work without a task key by its global id, so every host names a clash the
  same.
- **Agents in sandboxes mascc can't read** (stig): `mascc workspace attach --no-dir` attaches a task with no directory;
  the host's adapter sends the agent's generic hook events with paths relative to the sandbox's checkout, each writing
  `post` with the work's `state` (each changed file's blob ids and hunks against the base, from one `git diff` in the
  sandbox) and each `read` with the `versions` read. The work is judged by its lines and blob ids as any work is;
  `mascc diff` says its text is in the sandbox. Its events reach the host's log, and a host that applies it knows the
  same ([generic-hook.md](generic-hook.md) "Agents in a sandbox").
- **Distributed coordination over git** (stig): `mascc sync --once` exchanges a host's log with the other hosts'
  through refs under `refs/mascc/` of the shared remote: it fetches theirs and applies them (their warnings for this
  host's sessions are delivered at the next tool call), then pushes its own batch and the work in progress of its
  attached works, in one push, never forced. Transports: git (the remote and git's credentials), the host's own
  program per fetch and per push (`sync.transport: command`), or the host moving the refs itself (`--refs-in`,
  `--refs-out`, `--ack`). `mascc sync` alone is a daemon (`sync.interval` 2 s, `sync.idle_interval` 10 s); with
  `sync.transport` set, the end of a turn, a prepare and a landing push at once. A store has its own object database,
  works beside bare repositories, and several repositories of one remote can share one store (`MASCC_STORE`, `mascc
  setup --store`), into which mascc then writes nothing ([spec/distributed.md](../spec/distributed.md) §5).
- **The host decides what leaves it** (stig): `sync.content: metadata` (`MASCC_SYNC_CONTENT=metadata`, or `--content
  metadata` on `workspace attach` and `sync`) sends no file content to the shared remote: no work-in-progress commits,
  and log entries reduced to paths, line ranges and blob ids, with the symbol lists the work's host computes. Recorded
  per work and never loosened: a repository's policy can only tighten it. Other hosts judge such a work by its lines
  and the reported symbols, and their findings say so (`precision` `lines`, `names`); only its host lands it
  ([spec/distributed.md](../spec/distributed.md) §7, store schema 18).
- **No machine-local identifier leaves a host** (stig): under both content policies an exported log entry names paths
  relative to its work's directory (a file outside it is left out) and carries no transcript path, workspace
  directory, process id or login; the host's home, store and repository directories are replaced where a command or a
  tool's output names them. Other hosts judge the work as before and name it by its agent
  ([spec/distributed.md](../spec/distributed.md) §7 "Machine-local identifiers").
- **One task is one work across hosts** (stig): when a task's attempt moves to another host, that host's `workspace
  attach --task` continues the same work (its id, its workspace, its queued warnings and their ids), and the first host
  stops treating it as its own at its next sync. One task's works on two hosts never warn each other. `mascc workspace release
  --task` hands a work over explicitly ([spec/distributed.md](../spec/distributed.md) §2, store schema 19).
- **What a host system needs of the sync** (stig): with `MASCC_STORE` the first attach, hook or sync makes the store
  (no `mascc setup`), and a store made without `MASCC_MACHINE` says so when it syncs; `--refs-in` takes a git
  directory, and `push.bundle` never carries what the remote's branches have (or `--have <commit>`); `mascc land
  --record <commit> --target <branch>` records a landing whose commit is not here yet; `mascc sync adopt --force` lets a
  new store continue its host's log; `mascc sync remote-id <url>`; `mascc findings --all --hosts` lists the warnings
  other hosts delivered ([host-managed-checkouts.md](host-managed-checkouts.md)).
- **A findings feed for works between turns** (stig): `mascc findings --task <key>` and `mascc findings --all
  [--attached]` give a host, from outside any hook, the warnings queued for a work (or for every open work) as the
  objects of `MASCC_ANSWER=full`, with a cursor (`--since`), without marking them delivered: a host can wake an idle
  session, for example only for a conflict ([host-managed-checkouts.md](host-managed-checkouts.md)). The woken
  session's prompt hook (`UserPromptSubmit`, Claude Code and Codex) delivers its `interrupt` warnings, so an agent
  that answers without a tool call still has them.
- **Hook events from any harness** (stig): `mascc hook --agent generic` (or `MASCC_HARNESS=generic`) takes a host's
  normalised event (`read`, `write`, `exec`, `search` or `other` calls, prompts, batches, turn and session ends) as
  one small JSON object, records it as the Claude Code event it means, and answers with the warnings as data, the
  agent's text and, before a call, a decision; bad input exits 2 ([generic-hook.md](generic-hook.md)). A write with
  no pre-image (a harness that sends only the post, a pre that raced the write, a shell command that edits a file)
  gets its changed lines against what the work had before the call; a session id with `/` is one session; an optional
  `harness` names the session in status (store schema 16: `session.harness`). A work's undelivered warnings follow it
  to its next session (a new session id at each attempt; a re-attach ends the earlier ones).
- **Read commands that serve agents** (stig): `mascc diff --uncommitted` shows a symbol's changed lines with three
  lines of context (`--context`), not its whole definition, and takes `path:symbol` (warnings name symbols that way);
  `--from <work>` keeps one other work, and without a path lists the files it changed, with their lines. Its sections,
  and warnings' `Their work:` line, name a work plainly (workspace, task or agent, branch), without transaction,
  session or ULID task ids (`--verbose` and `--json` keep them). `mascc check --live` and `mascc status --warnings`
  open with a verdict ("Nothing blocks your landing; 3 things from 2 other works."; "Nothing blocks your landing yet;
  1 high-severity thing from 1 other work: whoever of you lands second will have to resolve it."), then one group per
  other work, without store terms (`--verbose` has the full report). Another work's uncommitted change never blocks a
  landing, in `check --live`'s exit code too. A warning names an agent without a label "another agent" with its
  workspace and branch, never by a piece of an opaque session id (a UUID). Plain `mascc check` ends each work's block with its
  verdict, also when it has findings and none blocks. **Looking is not depending:** a look with `mascc diff` is
  recorded as a `peeked` event only, with no dependency and no effect on landing order; reading the other work's file
  in its workspace, or the SDK's `read`, is the dirty read. Errors and `--help` say what to run next.
- **Two independent tools.** stig and the board never interface: each is usable alone, and an application that
  runs both composes them itself.
- **Warnings an agent can act on** (stig): a warning carries what the agent needs and says what to do in plain words;
  it names a mascc command only where the agent can run it (`warn.commands`, default `auto`: not in an attached
  workspace, not when the harness lands, and only when mascc is on the hook's `PATH`), landing commands only for an
  agent that lands, and git commands never in an attached workspace. Another work of the reader's own agent is "your
  own other work" ("another session of yours" without a title or with the reader's own, never a task key). It claims
  only what is true: what the agent built is stale only once the other change landed; until then the two changes meet
  when both land, and a host gets one `conflict` per clash (a read of the other's unlanded change is `awareness`). An
  attached work's agent, whose host may relay what it says to people, reads no codes (`[high]`, `[ww]`, `L4`, hunk
  headers) and no "snapshot", in the hook's answer and in `mascc findings` alike. A
  block's first line says how many warnings follow. After a pause, the agent is told at its next
  write what others changed in the files it had read or edited, and nothing when they changed none
  ([spec/hooks.md](../spec/hooks.md)).
- **Arrival notes** (stig): at a work's first read or search in a directory, one line says who else is changing files
  there and what landed there since the work began (`ledger/: Others here: reviewer is changing ledger/post.py (12
  lines), 4 min ago; …`): observed traces only, before the agent commits to a path. It comes with that read's answer
  and never interrupts; silent when the agent is alone there; `signals.arrival: false` turns it off (the `isolation`
  profile does); a host gets it as kind `arrival` under `MASCC_ANSWER=full` ([spec/hooks.md](../spec/hooks.md)
  "Arrival notes").
- **SDKs**: stig as a Rust library, and clients of both tools for TypeScript (Node and Bun) and Python
  ([sdk.md](sdk.md)); an ordered, resumable event stream of each tool ([events.md](events.md)).
- **Work that waits on a person** (stig): a host whose session waits for a person's answer holds its work
  (`mascc workspace hold --task <key> [--reason] [--until]`, any work with a task key): its lease doesn't expire and it
  isn't abandoned meanwhile, and other agents are told it is paused and why; `mascc workspace resume`, or the
  session's next hook event, resumes it ([host-managed-checkouts.md](host-managed-checkouts.md)).
- **Serving and hosting**: `mascc serve` (stig's gRPC service, mascc.v1, also across machines and through
  `mascc gateway` for sandboxes) and `mascc board serve` (the board's, mascc.board.v1, on a Unix socket or on TCP with
  TLS).
- **Tokens and grants**: short-lived signed tokens minted by project keys, and grants that say who may do what on a
  board.
- **Release binaries and `mascc version`.** Each release ships `mascc` for macOS (arm64, x86_64) and fully static
  Linux (musl, x86_64 and aarch64), with `SHA256SUMS` and a `manifest.json` a host pins against. `mascc version
  --json` names the version, the commit, the target, the store schema, the sync log format, the oldest git mascc runs
  with and the git it finds, and the features a host may depend on, each a stable name
  ([install.md](install.md)).
