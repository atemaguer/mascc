# Hook protocol

An agent runtime can report file access and session events to stig through `mascc hook`. A host can send the [generic format](../docs/generic-hook.md) defined in section 12. Claude Code and Codex have dedicated adapters for their native events. Each invocation reads one JSON object on stdin and may write one JSON answer on stdout. This file defines the protocol. See `crates/stig/hooks` (`hook.rs`, `settings.rs`, `payload.rs`) for the implementation.

Words: **MUST**, **SHOULD** and **MAY** have their usual meaning (RFC 2119). "The work" is the open transaction of the session's workspace.

## 1. How the harness runs the hook

`mascc setup` writes the hook entries (see `cli.md`, `setup`). Each entry runs one command line:

```
MASCC_HOOK=1 '/…/mascc' hook --agent claude-code   # Claude Code
MASCC_HOOK=1 '/…/mascc' hook --agent codex         # Codex
```

- `MASCC_HOOK=1` at the start is a **marker**: `setup` and `uninstall` find mascc's own entries by it (an entry is mascc's if its `command`, without leading spaces, starts with `MASCC_HOOK=1`). mascc does not read the variable. Every version MUST keep the marker as the first word of the command, so that `uninstall` also removes entries written by another version.
- The path is single-quoted for a POSIX shell. `setup` writes the path of its own executable ([schemas/setup-print.json](schemas/setup-print.json)). The git hooks `setup` installs (post-merge, post-rewrite, post-commit: `… check --all --warn --quiet --coalesce`; post-checkout: `… worktree adopt --quiet`) name the same command line; a clone has its own copy of the first three (section 9). Every installed command names its harness with `--agent` (section 8).
- Settings files (same JSON shape for both harnesses: `{"hooks": {"<Event>": [{"matcher": "*", "hooks": [{"type": "command", "command": "…", "timeout": 10}]}]}}`):

| Harness | `--scope local` (default) | `--scope project` | `--scope user` |
|---|---|---|---|
| Claude Code | `<workspace>/.claude/settings.local.json`, in every workspace | `<workspace>/.claude/settings.json` | `$CLAUDE_CONFIG_DIR/settings.json`, else `~/.claude/settings.json` |
| Codex | `<workspace>/.codex/hooks.json`, in every workspace (kept out of commits by `info/exclude`) | `<workspace>/.codex/hooks.json` | `$CODEX_HOME/hooks.json`, else `~/.codex/hooks.json` |

- Tool events get `"matcher": "*"`; lifecycle events have no matcher. Codex entries also have `"statusMessage": "mascc"`.
- `timeout` is **10** seconds for every event, and **120** seconds for `WorktreeCreate` / `WorktreeRemove`.

### Events registered

| Event | Claude Code | Codex | What mascc does |
|---|---|---|---|
| `PreToolUse` | yes | yes | Opens the work if needed; records the call (pending); checks write leases (may deny or ask); delivers queued warnings. |
| `PostToolUse` | yes | yes | Completes the call (`ok`); records its reads, writes and searches; queues warnings for other sessions; may sync the workspace (`automation.sync: auto`); delivers warnings. |
| `PostToolUseFailure` | yes | no | Completes the call as `failed` (with `error`). No accesses are recorded (only `PostToolUse` records them). |
| `PermissionDenied` | yes | no | Completes the call as `denied`. |
| `PostToolBatch` | yes | no | Closes calls of the batch that got no Post (`abandoned`); the sync point of a Claude Code session; delivers warnings. |
| `SessionStart` | yes | yes | Records the session; adopts an unknown workspace; may steer the session into its own workspace or enter shared mode; tells it about an automatic landing that was rejected. |
| `SessionEnd` | yes | yes | Ends the session; closes its pending calls (and its subagents'); lands committed work (`automation.landing: on-done`); removes clean workspaces made for its subagents. |
| `SubagentStart` | yes | yes | Records the subagent session; adopts its workspace. |
| `SubagentStop` | yes | yes | Ends the subagent session; boundary signal, only when the subagent wrote files in the event's workspace since its last boundary and one of them is still uncommitted there (never for work it committed, or did in a workspace of its own); on-done landing of its workspace. |
| `Stop` | yes | yes | End of a turn: boundary signal; closes pending calls; on-done landing. |
| `TaskCompleted` | yes | no | Boundary signal (agent teams). |
| `UserPromptSubmit` | yes | yes | New turn: closes pending calls; delivers queued warnings at `interrupt` (not the digest, not the idle notice), as `additionalContext`. |
| `CwdChanged` | yes | no | Updates the session's workspace. |
| `WorktreeCreate`, `WorktreeRemove` | only with `setup --workspaces` | no | Replace Claude Code's own workspace handling (section 6). |

Any other `hook_event_name` (or none) is recorded as a lifecycle row and has no answer.

## 2. Input: the stdin JSON

One JSON object. Every field is optional; a missing or wrongly typed field never makes the hook fail. mascc reads these fields (other fields are ignored, but kept when payload capture is on, section 7):

| Field | Type | Events | Use |
|---|---|---|---|
| `hook_event_name` | string | all | The event. |
| `session_id` | string | all | The session. Without it, nothing is tied to a session. |
| `agent_id` | string | subagent events and calls | A subagent: its session id is `<session_id>/<agent_id>`. (A generic session id never names a subagent, §12.) |
| `agent_type` | string | subagent | Stored on the session; a boundary's agent name. |
| `cwd` | string | all | Which repository and workspace (else the hook process's cwd): the clone that contains it (kind `clone`: its own config says which, [store.md](store.md) §7.1), else the workspace of kind `git-worktree` that contains it, unless `MASCC_WORKSPACE` names one (section 7). |
| `transcript_path` | string or null | all | Only for harness detection (section 5). |
| `tool_name` | string | tool events | The tool. |
| `tool_input` | object | tool events | What the tool will do. Strings over 4096 characters are truncated before storage. |
| `tool_response` | any | `PostToolUse`, `PostToolUseFailure` | What the tool returned (read text, search hits, shell output, test result). Shapes are undocumented by the harnesses; mascc parses them leniently. |
| `tool_use_id` | string | tool events | Pairs Pre with Post within the session (below, "A call's id"). Without it, a key from session, tool and a hash of `tool_input` is used. |
| `prompt_id` | string | tool events (Claude Code) | Groups calls of one user turn. |
| `turn_id` | string | Codex tool events | Mapped to `prompt_id`. |
| `model` | string | Codex (all) | Stored on the session. |
| `duration_ms` | number | Post events | Call duration (else Post time minus Pre time). |
| `error`, `reason` | any / string | `PostToolUseFailure`, `PermissionDenied`, `SessionEnd`, `SubagentStop` | Call error; session end reason. |
| `tool_calls` | array of `{tool_use_id}` | `PostToolBatch` | The calls of the batch. |
| `task_id`, `task_subject` | string | `TaskCompleted` | A boundary's task name. |
| `name` | string | `WorktreeCreate` | Workspace name. |
| `worktree_path` | string | `WorktreeRemove` | The git worktree to remove (Claude Code's name for the field). |

**A call's id.** A `tool_use_id` names a call of its session, and only while that call is open (its Pre seen, its Post
not yet). A Pre whose session has an open call of that id is the same call again (its pre-state replaced); any other Pre
begins a new call: another session's call of the same id (of this store, or applied from another host's log,
[distributed.md](distributed.md) §2 "Applied before touched") is never it, nor is an ended call of its own session (a
host may number its calls per session, `c-1`, `c-2`, …, and start again when a session resumes). A Post ends its
session's open call of that id; with none, its session's newest call of that id that the end of its turn abandoned (a
late Post); with none, it is a call of its own, with no Pre. A `PostToolBatch` closes the listed calls of its session
and its subagents only. The store keeps a call under its id when no call has that key, else `<session>::<id>` (then
`<session>::<id>::<n>`); `call.tool_use_id` is the id as given. Before, a call was kept under its bare id: a second
session's Pre of an id took the first session's call over.

Lifecycle rows keep the other fields (each string cut to 512 characters), except `session_id`, `hook_event_name`, `transcript_path`, `tool_input`, `tool_response`.

### From tool calls to reads, writes and searches

Paths inside a workspace are recorded relative to it; others are absolute ("external").

| Tool (`tool_name`) | Records |
|---|---|
| `Read` | a read of `file_path`, with the line range shown (`offset`, `limit`, or the response's `startLine`/`numLines`) |
| `Edit`, `MultiEdit`, `Write`, `NotebookEdit` | writes of `file_path` (`notebook_path`), with the changed lines, from a pre-image taken at `PreToolUse` and the file after the call |
| `Grep` | a predicate (pattern, path, glob, type) and reads of the matched lines (at most 500 matches, 100 files) |
| `Glob` | a predicate (pattern, path) |
| `Bash` (Claude Code; Codex shell calls also arrive as `Bash`) | the command is parsed: `cat`, `sed -n`, `head`, `grep`/`rg`, … become reads and predicates, redirections and known writers become writes; a command not understood is `exec` (opaque) and the files the work had written are re-hashed to see if it changed them; a file it changed that did not differ from HEAD before it (`git status` at Pre and at Post, HEAD not moved by anything but a commit) is diffed against HEAD's text, so its changed lines are recorded as writes of that call, with their text, also when the work had not written the file before (a new text file: whole; a new binary file: not recorded) |
| `apply_patch` (Codex) | writes of every file in the patch text (`tool_input.command`), moves included |
| `mcp__*` and other tools | nothing (the call is still recorded) |
| a generic `other` (§12: `tool_input.mascc_unseen` true, whatever its tool name) | watched as a `Bash` command mascc can't follow: the files the work had written are re-hashed, the files that differ from HEAD are noted at Pre and compared at Post, and, as below, the files that differ from what the work had before the call are its writes, with their changed lines (`detail.via` `other`); nothing else |

**A write with no pre-image.** A call's changed lines come from the file at `PreToolUse` against the file at `PostToolUse`. When the hook saw no usable pre-image, it diffs against **what the work had before the call, as far as mascc knows**: in an attached workspace ([store.md](store.md) §7.4) the work's last published state (the hook publishes it after each write, so it is the state after the work's previous call), else its base; in a git worktree or clone, HEAD. That is the case for:

- a `Write`, `Edit`, `MultiEdit` or `apply_patch` with no `PreToolUse` (a host that sends only the post; a hook installed mid-call), whose write is otherwise whole-file;
- a generic `write` or `apply_patch` whose `pre` came after the write (a host's notice that raced it, §12), whose pre-image already is the new text;
- a shell call (`Bash`, a generic `exec`) or a generic `other` with no `PreToolUse`: every file of the attached directory that differs from that state (in a git worktree or clone: every file that differs from HEAD and the work had not written), as a watched command's (above);
- a generic `exec` mascc can't follow, or a generic `other` (§12), also with its `pre`: the files that differ from that state and its watch did not record.

So a write of these gets **line precision**, `old_start`/`old_end` and `version_before` set (the version it was diffed against), `detail.pre` `"known"`, and is judged as one with a pre-image (the same lines, the same definition: a `ww` at host severity `conflict`). A file whose content is what the work's last recorded write of it left is not the call's. What "known" can't see: in an attached directory, writes since the last publish by calls the hook did not hear of are attributed to this call; in a git worktree or clone, lines the work changed before in a file it had written are counted again (HEAD is older than the work's own earlier writes): wider, never other lines. A new file, a binary or one over the pre-image limit is still a whole-file write.

A `Bash` call that runs `mascc diff --uncommitted <target>` is also recorded as a look at the other work (a `peek` row of source `command`, the `peeked` event): looking is not depending, so it is no read of their version, makes no dependency and orders no landing ([cli.md](cli.md#mascc-diff---uncommitted)). A `Read` of a file inside another open work's workspace that the work changed and has not landed is a read of its version (source `read`, `findings.md` `dirty_read`).

When the workspace's kind has **traced access** (section 11), a `Bash` call also records the files its processes read and wrote, as the system saw them: so also the reads of an interpreter, a heredoc script, a loop or a test run, which the table above can't see. They are merged with what the table records, without counting a file twice, and the call is then no longer opaque.

## 3. Output: what mascc prints

- **Exit code 0, always** (exception: `WorktreeCreate`/`WorktreeRemove`, section 6).
- **stdout**: nothing, or exactly one JSON object, with no trailing newline:

```json
{"hookSpecificOutput": {
  "hookEventName": "PreToolUse",
  "additionalContext": "[mascc] Warnings about parallel work in this repository:\n- [medium] pkg/geo.py: … [stale_read]",
  "permissionDecision": "deny",
  "permissionDecisionReason": "…"
}}
```

  - `hookEventName` (required): the event answered: `PreToolUse`, `PostToolUse`, `PostToolBatch` or `SessionStart`. The answer of a `PostToolUseFailure` is named `PostToolUse` ([gaps.md](gaps.md#hooks)).
  - `additionalContext` (optional): text for the model.
  - `permissionDecision` (optional, `PreToolUse` only): `"deny"` or `"ask"`, with `permissionDecisionReason`. mascc never answers `"allow"`.
  - No other keys. (A host that reads the answer itself may ask for one more top-level key beside `hookSpecificOutput`, `mascc`: `MASCC_ANSWER=full`, "The answer for a host" below. Without it the answer is exactly as above: Claude Code and Codex reject unknown fields.)
- **stderr**: free text, not part of the contract (for example a renamed environment variable, one line per process). A harness MAY show it.

### When there is an answer

| Event | Answer |
|---|---|
| `PreToolUse` | A write lease held by another work on a target file under a `deny` or `ask` path rule → `permissionDecision` and its reason. Otherwise queued warnings (except those held for a sync), and once a note that another session started working in the same checkout (shared mode); at a call that may write, the note after a pause (below). After a `deny`, no warnings: they stay queued (a denied call's context may not reach the model). |
| `PostToolUse` | Queued warnings, including those this call caused for itself, and the arrival note of the work's first read or search in a directory ("Arrival notes" below); a sync's result; "the work is active again" after a write to prepared work; for Codex, "ran the tests; result unknown" when a test command's outcome can't be read. |
| `PostToolBatch` | Queued warnings, and a sync's result (a Claude Code session that sends this event is synced here, not at each `PostToolUse`). |
| `SessionStart` (top-level session only) | Shared-mode or steering text; the reason why the last automatic landing of this workspace was rejected. |
| `UserPromptSubmit` | Queued warnings at `interrupt` (except those held for a sync), not the digest ("At a prompt" below). |
| Other events | None. |

### Warning delivery

- A change by work B that concerns session A (A read, called or wrote what B changed) is **queued** for A when B's `PostToolUse` is handled. It is delivered at A's **next** `PreToolUse`, `PostToolUse`, `PostToolBatch` or `UserPromptSubmit` that has an answer when its tier is `interrupt`, at A's next natural break when it is `digest` (below), and **once**: a delivered warning is marked delivered and never repeated. Warnings for a subagent go to its top-level session's queue.
- **At a prompt** (`UserPromptSubmit`, Claude Code and Codex): a session woken by a prompt (its user's, or a host's own short one) may answer without any tool call, so the prompt's answer (`additionalContext`) delivers the session's queued warnings at `interrupt`, by the same rules as `PreToolUse`: once and marked delivered, the size limits (`warn.max_per_delivery`, the context budget), the ceiling on interruptions, advice held for a sync stays held, the reader's command filter ("Commands in agent-facing text"), own-work naming; under `MASCC_ANSWER=full` they are in `mascc.warnings`. `digest` warnings are not delivered at a prompt, even after the end of a turn: the digest the turn's end made due comes at the session's next tool call. The idle notice ("After a pause") stays at the next call that may write. *Test:* conformance `prompt_delivery.rs`.
- **Who is told** (`mascc check --warn`, and the findings a landing check queues): two sessions in one checkout share one work, so a finding is about either the work as a whole or one call's access, decided by its kind. A finding about **one call's access**, `isolation_violation` with `violation: cross_workspace` ("Isolation broken: you accessed <file> in workspace <ws> …", or "you read <n> files in workspace <ws> …": one warning per session and other workspace while its work is open, updated as it reads more there until it is delivered, [findings.md](findings.md)), is queued only for the top-level sessions whose calls (the finding's `callIds`) made the access (a subagent's call: its parent's); the work's other sessions did nothing and are not told. Every other kind is about the **work as a whole** and is queued for every live top-level session of the work: `ww`, `stale_read`, `write_skew`, `dirty_read`, `read_version_mismatch` and `phantom` (what the work read or wrote, which its landing depends on whichever session did it), `isolation_violation` with `violation: shared_workspace` (another agent is working in this checkout), and the notices of a landing a live warning was about. *Test:* conformance `notify.rs` `a_cross_workspace_access_is_told_only_to_the_session_that_made_it`.
- The block is `[mascc] <n> warnings about parallel work in this repository:` (`1 warning`; `<n>` is how many messages follow, not counting the last lines about warnings left over or held; with none, only a held line: `[mascc] Warnings about parallel work in this repository:`) then one line per warning, `- [<severity>] <path>: <text> [<finding id>]` (an attached work's agent: `- <path>: <text>`, "Text for an attached work's agent" below), highest severity first, then oldest first. The finding id (`ww`, `stale_read`, `write_skew`, `phantom`, `dirty_read`, `read_version_mismatch`, `isolation_violation`, `opaque`, `duplicate`: [findings.md](findings.md)) ends the warning's first line, in brackets, as in `mascc check`'s text; a notice that is not a finding (a checkpoint, a landing, a sync) has none. Neither harness accepts unknown fields in the answer, so the id is only in the text. Continuation lines of a warning start with two spaces (`  Now: …`, `  Diff:`, `  See their current code: \`mascc diff --uncommitted <target>\`` (`<target>`: the file, or `<path>:<symbol>` for a symbol: a bare name may be another file's symbol or a branch's name), which only a reader who may run it gets: "Commands in agent-facing text" below).
- Only `high`, `medium` and `low` warnings are delivered, and only when `warn.enabled` is true and the finding's rule is not `"off"`.
- **The envelope** ([findings.md](findings.md) "What a warning carries") follows the warning's text and its code lines (`Now:`, `Returns:`, `Diff:`), in at most three lines: `  Their work: <user>; task "<task>"; last commit "<message>"; <state>[, still being worked on].` (only what is known; a task key that is an opaque id, a ULID, a UUID or a long hex string, is left out: it names nothing for the agent; for a work its host holds, [store.md](store.md) §5.2 "Held", instead of whether it is worked on, the work named and why it waits: `uncommitted; Builder ("Add a glossary") is paused: waiting on Alice.`; its JSON envelope has `paused`: `{reason, since, until, text}`; for an idle work, [store.md](store.md) §5.4, how long instead: `uncommitted, idle for 3 hours.`, JSON `idleSince` and `at`), `  For you: <order>. <where it stands>.`, claiming only what is true for the reader. What it built or read is stale only when the change is visible to it: landed on its target ("It came after your write of README.md line 5: what you built is stale. Your workspace does not have it yet. It doesn't block your landing."; "Your write of … came after it, without it: what you built is stale."; "It came after your read of …: what you looked at changed."; "Your read of … came after it, without it: what you looked at is out of date."; when its workspace has it now and the agent's write or read came after the landing, only "Your write of … came after it."). A change that has not landed (uncommitted or committed) is in another workspace, never in the reader's files (two sessions in one checkout share one work), so nothing it built on changed: "Your change to docs/words.txt line 3 and theirs will be combined when both land; check they fit together." (a write; when the warning's text says that both changed the same lines, its verdict "Whoever integrates second will have to resolve a conflict there", they do not simply combine: "Your change to docs/words.txt line 3 and theirs overlap: they conflict when the second of you lands."), "What you read in … does not have their change: they have not landed it." (a read), and "Nothing is decided until one of you lands." when the envelope says nothing else; with the state unknown, the order only ("It came after your write of …."). For a warning matched by name only, the order is "It may concern you: a name matches, mascc did not check more.", or, when the other change adds a reference to a name the agent's change removes, "When both land, their new reference breaks unless one of you adapts (matched by name)."), and `  Do: <what to do>` when the text has no command already: the action in plain words, then, for a reader who may run it, how to look. Uncommitted or committed work: `account for their change before you change <your place> again` (the agent wrote there; else `before you rely on what you read in <place>`), then ` See their change: \`mascc diff --uncommitted <path>\`.`; landed work: `read <place> again before you change it` when its workspace has it, else `make your change fit it: your landing will be checked against it`, then `` `mascc check` says whether your work still conflicts with it.`` (`<place>` is the agent's own file and lines it touches, `README.md line 5`). Then the **hunks** of a warning judged by names: `  Their change, <path> @@ -a,b +c,d @@:` and its lines indented by four spaces (at most 3 hunks, 2 lines of context, 8 changed lines each; then `  N more hunks in this change: \`mascc diff --uncommitted <path>\`` (without the command where the reader may not run it)). The line `  See their current code: …` stays last. With `warn.uncommitted` false, no line names `mascc diff --uncommitted`; with `warn.other_users: names`, no line has code.
- **Warnings about other branches** (kind `branch`, queued by `mascc branch fetch`: [cli.md](cli.md#mascc-branch), [store.md](store.md) §8): `- [<severity>] <path>: Branch <branch> (<author>) <what> (committed on <branch>, not on <target>). <why you>.`, where `<what>` is ``changed the signature of `h0`: `def h0(x)` → `def h0(x, y)` ``, ``removed or renamed `h0` ``, ``changed the body of `h0` `` or `changed lines a–b`, and `<why you>` is, for example, ``Your lib/m10.py line 6 calls `h0` `` or `You read lib/h.py lines 1–9` (`high` when a line of the agent's uses a changed or removed name, else `medium`). Its envelope: `  Their work: user <author>; last commit "<subject>"; committed on <branch>, not on <target>.`, `  For you: <order>.` (as for any change not landed) and `  Do: see it with \`git fetch <remote> <branch>\` and \`git show <commit> -- <path>\`; it reaches you when it lands on <target>.` (once it landed on the target: `landed on <target>`, and "merge it into your branch"). Nothing is said about other machines' uncommitted work.
- **Tiers and delivery levels** ([policy.md](policy.md) "Signals"): each queued warning is in a tier class, whose tier is its delivery level unless `signals.delivery.<kind>` or `signals.tier.<class>` says otherwise. At `interrupt` (by default: `ww`, breaks, and the exceptions: the target changed lines the work changed, the work can't land as it is, a changed or removed name its code uses, a sync that conflicts, a rejected landing for an agent that lands; the first "another agent is in this checkout"; and a `duplicate` of the same new names in the same file while neither work has landed, which is about to be a conflict) it is delivered at the next tool call. At `digest` (by default: stale reads, sync notices, "another agent is in this checkout" after the first time, phantoms, the other duplicates (`duplicate`: names in other files, shared new lines) and the other findings) it is held until the agent's next **natural break**: the `PostToolUse` of a shell call that committed (HEAD moved) or of a test run that passed (a green line that succeeded), whatever `automation.boundaries` says; the end of its turn (`Stop`: the digest comes at its next delivery); or a request (`mascc status --warnings`). At `silent` (by default: reads of another workspace by themselves, notices for another role, anything moot), it is never delivered by the hook. A warning moot when it would be delivered (the other work was aborted, or landed under a read; the agent read the file again where it can see the change; a stale read of what the work only read, read more than `warn.reads_fade_after` before the change came; the other work's copy of the file is its integration branch's, so it has no change there) is marked superseded (`moot: <why>`) instead, never shown.
- **One message per other work and topic.** When a delivery has several warnings from one other work in one tier class, they are one message: `- [<highest severity>] <who>: <n> <topic>[, in <dir>/]: <file> (<count>), <file>. [<finding id>]`, where `<who>` is the other work as its warnings name it (`bob (workspace wt-b, branch b)`) and `<topic>` says what it did (`changes to lines you are also changing`, `landed changes over lines you changed`, `changes that break code one of you calls`, `changes to names your code uses`, `changes to lines you read`, `definitions or lines you both wrote`, else `warnings`); then one line per warning, `  · <its first line, without who>` (cut at 240 characters); then `  Do: <what to do>. Details: \`mascc check --live\`.` (without the command where the reader may not run it). Each warning is marked delivered, as alone. A warning about the agent's own work, or alone in its group, is shown as before.
- **Several stale reads are one line.** When a delivery has three or more stale reads of what the work only read (tier class `stale_read`: no changed signature or removed name its code uses, nothing that stops its landing; not one whose text says its change uses or refers to what changed), whatever work changed the files, they are one message, before the grouping above: `- [<highest severity>] <n> files you only read changed since you read them[, in <dir>/]: <file>, <file>, <file>[ and <m> more][ (<who>[ and <k> other works])]. None of them changed a signature or a name your code uses. [stale_read]` (`<n>`: distinct files; the first three named, in delivery order; `<who>` as above, for those with another work as their source; a landed change names none), then `  Do: read a file again before you rely on it. Details: \`mascc check --live\`.` (without the command where the reader may not run it). They take one place of `warn.max_per_delivery` and are counted once, as one line of at most 320 characters, in the size limit below; every one of them pending is taken at once and marked delivered, as alone. With `MASCC_TEST_TIERS=off`, no grouping. A stale read the agent read long before the change came is not told at all (`warn.reads_fade_after`, [policy.md](policy.md) "Moot"). *Test:* conformance `stale_read_flood.rs`.
- **The ceiling** (`signals.budget`): once a session was interrupted that many times in the last hour, what would interrupt waits for its next natural break (the exceptions still interrupt), and the block's last line says `- N more warnings held: this session's interruptions reached their ceiling (B an hour, \`signals.budget\`). They come at your next commit or passing test run. See them: \`mascc status --warnings\`.` (once per change of N; the last sentence only where the reader may run it). An attached work whose attach set its own ceiling (`mascc workspace attach --interruptions-per-hour`, [store.md](store.md) §7.4) has that ceiling instead, and it counts the interruptions of the work, across its sessions (a host may start a session per turn), not of one session; the line then says `this work's interruptions reached their ceiling (B an hour, set for this work at its attach)`. *Test:* conformance `attached.rs` `attach_sets_the_work_s_interruption_ceiling_counted_across_its_sessions`.
- **Size limits**: at most `warn.max_per_delivery` warnings (default 5; for an attached work whose attach gave `--max-per-delivery`, that number: conformance `attached.rs` `attach_sets_the_work_s_max_per_delivery_over_the_policy_for_that_work_only`); one warning's text is at most 1400 characters (code lines are dropped to fit); the block stops before the warnings' texts pass 1800 characters (the first warning is always included). The envelope and the hunks come on top of these limits, and count in the task's budget. Left-over warnings stay queued, and a last line says `- …and N more (run \`mascc check --live\` in this workspace to see all).` (the parenthesis only where the reader may run it) Other notes are joined to the block with a blank line, so the whole `additionalContext` can be longer than 1800 characters.
- **How a warning names another work.** Its agent's label (`MASCC_AGENT`, its own or its parent session's; an attached work's `--agent`); else `agent <session>` when the session id reads as a name (a host's own ids, `agent cc-bob`); else, for an opaque session id (a UUID, as Claude Code and Codex give, or a long hex id, as the SDK makes), `another agent`; then where it works, `(workspace <directory name>, branch <b>)` (an attached work: its labels, `(for Ada; "Billing")`). Never an id: no fragment of an opaque session id (`agent fc6165cd`), no workspace id, and no task key that is an opaque id (a ULID, a UUID, a long hex string) in `Their work:`; the workspace and branch tell two unlabelled agents apart. The same in every warning (live, from `check --warn`, a landing's notices, the note after a pause) and for every reader; the structured `from.agent` of the SDKs and `--json` keep the session's name (`agent <8 characters of its id>`) for programs. Not yet in the note to agents that share one checkout, nor in the note that steers one to a workspace of its own: they still say `agent <8 characters>` without a label. *Test:* conformance `agent_text.rs` `a_warning_names_an_unlabelled_agent_by_its_workspace_and_branch_never_by_its_session_id`.
- **The reader's own other work.** One agent may have several works open at once in one repository (a host that runs the same agent on several tasks, each in a workspace of its own). A warning about one of them delivered to another, where the source session and the reader's top-level session go by the same agent label (`MASCC_AGENT`, or the attachment's `--agent`; a session without a label is never matched), names it `your own other work, "<title>"` instead of the agent and its workspace (`<title>`: an attached work's `--title`; another work's branch, else its task, else its workspace's name), or `another session of yours` for an attached work without a `--title` (its task key is its host's id, never a name: [store.md](store.md) §7.4) or whose title is the reader's own (a host may title each session by its first prompt line, so two sessions can share one; the title would name the reader), and `in their uncommitted work` becomes `, not committed yet` (`another session of yours is also changing line 2 (you changed line 2), not committed yet.`). An attached work's agent is its session's `MASCC_AGENT`, else its attach's `--agent`, also where the warning names it to anyone (`builder (for Ada)`, not `agent <session>`). The text is rewritten at delivery; what the store keeps, and the structured `from.agent` of the SDKs, is unchanged. Its tier and severity stay as for another agent's work: the reader can no more change its other work from its own session and workspace than another agent's, the two meet when the second one lands as anyone's do, and an interruption costs the same. *Test:* conformance `agent_text.rs` `another_work_of_the_readers_own_agent_is_its_own_other_work`, `warning_claims.rs`.
- The hook's run time is stored with each warning it delivered (`notification.hook_ms`), so that a delivery the harness dropped after its timeout can be seen.

### Text for an attached work's agent

An attached work's host may relay what its agent says to people, and the agent repeats what it reads. So the warnings of a reader whose work is attached ([store.md](store.md) §7.4) carry no code a person would have to look up, in the block and in the host's data's `text`:

- each warning is `- <path>: <text>`: no `[<severity>]` and no `[<finding id>]` (both stay in the host's data, `rank` and `kind`; a consolidated message likewise);
- lines are `line 4`, `lines 4–9`, `before line 4` (not `L4`, `L4-9`), in the text's sentences (not in its code lines or between backticks);
- the other work is named without `for <requester>` when its requester is the reader's own (`--for` of the reading work): `builder (for local)` is `builder`, `builder (for local; "Docs")` is `builder ("Docs")`;
- no task key: an attached work is named by its agent and labels, or as the reader's own other work (above);
- no command: its host runs mascc and git, so every tier of "Commands in agent-facing text" below is taken out (unless `warn.commands` is `on`), in the hook's answer and in the feed's `text` alike (`mascc findings`: the text is the one the work's hook would give its agent);
- no mascc words for a version of the code: "snapshot" is said in words of the reader's checkout (a live warning: "You don't have their change in your checkout yet"; a landing check's "you read L4 at your snapshot; main has since changed L4" is "you read line 4; main has since changed line 4", "after your snapshot" is "after you started", "before your snapshot was synced" is "before your checkout was brought up to date", "that your snapshot didn't have" is "that your checkout didn't have");
- a hunk's header names its lines in words: `  Their change to <path>, line 6:` (`lines 6–8`; `after line 5` for lines only removed), not `  Their change, <path> @@ -6,1 +6,1 @@:`.

*Test:* conformance `warning_claims.rs` `two_sessions_on_the_same_line_both_uncommitted_have_one_conflict_each_and_plain_text` (the hook and the feed).

Every other reader (Claude Code and Codex in a worktree or clone, an SDK's `format()`) keeps the block's format, which `mascc check`'s text shares and the bench and the dogfood sessions read; human CLI output and `--json` keep the codes. *Test:* conformance `warning_claims.rs`.

### Commands in agent-facing text

A warning is self-sufficient: an agent can act on it without running anything. What it needs is inline (the other side's current lines, `Now:`, `Diff:`, the hunks, within the size limits above), and its `Do:` says the action in plain words. Commands come only as an optional last sentence, in three tiers, each given only to a reader who can and should run it; elsewhere the sentence is taken out (or reworded) and the rest of the text stays:

| Tier | Commands | Named for |
|---|---|---|
| Reads | `mascc diff --uncommitted`, `mascc check` (`--live`), `mascc status --warnings`; `see \`mascc status\`` (else "no reason recorded") | `warn.commands` ([policy.md](policy.md)): `on`: always; `off`: never; `auto` (default): a reader whose workspace is not attached, whose `automation.lander` is not `harness`, and whose hook finds a program `mascc` on its `PATH` (one `stat` per `PATH` entry at the event: the hook runs in the agent's environment, so a sandbox without mascc, or a host that runs the hook by its full path and gives the agent none, gets no read command). |
| Landing | `mascc land`, `mascc prepare` | An agent that lands its own work: `automation.lander: agent` and not an attached workspace (its host lands). Never `mascc abort` or `mascc workspace …`. |
| git | `git merge --autostash`, `git fetch`, `git show`, rebasing | An agent that does that git step in its own workspace: every kind but `attached`, whose host merges and lands. There, "Bring `<target>` into your workspace (`git merge --autostash <target>`) and update your `<what>`." becomes "Your landing will be checked against it: update your `<what>` to fit it.", and a landing check's "rebase onto `<target>`, resolve the conflict" becomes "your landing will be checked against it: make your change fit it." |

The hook applies this to its whole answer (`additionalContext`, `permissionDecisionReason`) before the Codex adaptation below. The SDKs' `invalidations()` and `format()` do it for the reads and landing tiers, with `warn.commands auto` naming them unless the workspace is attached or `automation.lander` is `harness` (a harness's `PATH` is not its agent's). Human-facing output (the CLI's help, messages, `mascc status`, `check`, `prepare`) is unaffected. *Test:* conformance `agent_text.rs`.

### After a pause

A work whose lease expired while its agent was idle ([store.md](store.md) §5.2 "Afterwards") lost its write locks and its task's reservation; what matters to the agent when it comes back is what others did meanwhile. When the work is made active again by a session that worked in it before it expired, that session is told once, at its next `PreToolUse` of a call that may write (`Bash`, `Edit`, `Write`, `MultiEdit`, `NotebookEdit`, `apply_patch`; not one a lease denies, whose context may not reach the model), what other works wrote, between the work's last call before the expiry and its coming back, in the files it had read or edited:

`[mascc] While this work was idle, reviewer changed ledger/post.py lines 40–62, which you had edited. Read it again before you change it.`

Several: `… bob changed a.py line 3 (you had read it); carol changed b.py (you had edited it). Read them again before you change them.` The writer is named by its agent label (`your own other work, "<title>"` for the reader's own agent, as above), with the lines its writes span. When a change is in another workspace (not in the reader's files yet), the action is `Account for what they changed before you change it: their change is not in your workspace yet, and both works meet when the second one lands.` When no other work wrote such a file, nothing is said at all. A work its host held (`mascc workspace hold`, [store.md](store.md) §5.2 "Held") did not expire, so it lost nothing and gets no such note; the next event of its sessions that shows its agent working (not a `Stop`, `SubagentStop`, `SessionEnd`, `Notification` or `PermissionRequest`) resumes it, without its host saying so. The note has no store words (no transaction id, lease, lock or reservation), for every workspace kind. *Test:* conformance `lease.rs`.

### Arrival notes

The warnings say what already went stale or conflicts. Before that, an agent that enters a place can use the traces others left there before it commits to a path. At a work's **first read or search in a directory**, the answer of that call (its `PostToolUse`) says, in one bullet of the warning block, which other works changed files there:

`- [low] ledger/: Others here: reviewer (for Alice; "Billing") is changing ledger/post.py (12 lines), 4 min ago; atlas (workspace wt-a, branch a) landed changes to ledger/fees.py (3 lines), 20 min ago.`

- **The area** is a directory, not recursive: the files directly in it (`./` is the top directory's). A read's is the directory of the file it read in the work's own workspace (a `Read`, a shell read); a search's (`Grep`, `Glob`, a shell search) the directory it searched (a search of one file: that file's directory); the lines a search showed are not arrivals of their own. Why a directory: it is what an agent enters (it lists it, reads a file and its siblings, searches it), it needs no parser and so is the same for every language, and a module is a directory, or a file in one, in most of them; a recursive area would make a read near the top of the repository tell everyone about everything.
- **Once per work and area**, said or not: a later read there says nothing, whatever happens meanwhile (what then concerns the work comes as warnings). At most four areas per call.
- **What it says: observed facts only**, from what mascc recorded of the other works' calls (never what anyone declared): the other **open** works whose writes touched files of the area, then the works that **landed** such changes since this work began (the reader's base: a landing before it is in its checkout already), the most recent first in each; for each, who (as warnings name a work: an attached work by its agent and labels, `title` and `for` as its attach stored them, any other by its agent, workspace and branch; another work of the reader's own agent as `your own other work, "<title>"`, "Warning delivery" above), which files (the most recently changed first, at most two, then `and N more files`), how many lines its writes there span (the union of their ranges, when known) and how long ago it last wrote there, or landed. At most three works, then `and N more works`. Never the reader's own work, another session of its workspace (it shares the work), an aborted or abandoned work, or (with `warn.other_users: none`) another user's open work.
- **Silent when there is nothing to say**: an agent alone, or a directory no other work changed, gets nothing, and nothing is queued.
- **Delivery.** It is a notice of kind `arrival` (severity `low`), queued for the session's top-level session at the call that arrived. Its delivery level is always `digest` (`signals.delivery` and `signals.tier` do not name it), and that call's own answer counts as its break: it comes with the read, after every other warning of that answer, and only while it fits the delivery's limits (`warn.max_per_delivery`, or the attach's `--max-per-delivery`, and the context budget); it never takes a warning's place. When it does not fit, it is counted in the `…and N more` line and waits for the next natural break, as any digest. It never interrupts: it does not count toward the ceiling on interruptions (`signals.budget`), is not delivered at a prompt, and a host never wakes a session for it (its host severity is `awareness`; the findings feed lists it only while it is queued). For an attached work's agent it is plain ("Text for an attached work's agent"): `- ledger/: Others here: …`, without `for <requester>` where it is the reader's own; it names no command.
- **Idle and dormant works** ([store.md](store.md) §5.4): an open work nothing was heard of for `warn.idle_after` is named as idle, with when it changed the files, not as changing them now (`bob (workspace wt-b, branch b) changed docs/guide.md (1 line), 5 h ago, and is idle`; its `others[]` object has `idleSince`); one dormant (`warn.dormant_after`) is left out, and a directory where only dormant works changed files is quiet. Ages from two days are in days (`3 d ago`), not hours.
- **Off** with `signals.arrival: false` ([policy.md](policy.md)), or `warn.enabled: false`. On by default, for every kind of workspace: the agents of an attached host see each other only through it, and a git worktree's or a clone's agent has no other way to see who is changing a directory before it starts there.
- **Not at session start**: neither harness's `SessionStart` names the paths of the work's instructions, so there is no area to arrive in before the first read. Not in a clone joined to a coordinator on another machine (section 10: its hook shows the coordinator's queue from its cache, where a note would only come at a break), nor through the SDKs.

Under `MASCC_ANSWER=full` it is in `mascc.warnings` ("The answer for a host" below): `kind` `arrival`, `severity` `awareness`, `delivery` `digest`, `tier` `arrival`, `path` the area, `lines` and `other` null, and `arrival`: `{area, paths, others}`, `paths` the files of the area the other works changed, `others` one object per work (the `other` object, with its `files` there, `[{path, lines}]`, and `at`, its last write there or its landing, in epoch ms) ([schemas/warning.json](schemas/warning.json)). Its id is stable per work and area. *Test:* conformance `arrival.rs`, the schema in `spec.rs`.

*Cost:* the hook marks the areas a work arrived in (one `meta` row per work) and, at a first arrival, makes one indexed query for the other works (none open and nothing landed since: it stops there) and one for their writes in the area; measured with 50 other open works in the repository, [gaps.md](gaps.md#hooks).

### Codex differences in the answer

- Codex fails a hook that answers `"ask"`: mascc answers `"deny"` instead, with a reason that starts "Approval required by the repository's mascc policy (Codex hooks can't ask, so this is a deny; ask the user to approve)."
- When the text asks the agent to bring the target branch in (`git merge --autostash`, "rebase onto", "into your workspace"), mascc adds: "If git cannot write here (a sandbox error such as \"Operation not permitted\" or \"unable to lock\"), tell the user, and do not continue against the old code."
- A steered Codex session is reminded of its workspace at its first tool call.

### The answer for a host

A host that runs the agent and reads `mascc hook`'s stdout itself (it passes the harness's answer on, and drops keys it does not know before the model sees anything) needs data, not prose: to show people who works where and what collided, to count during a trial period, and to decide itself what to do. With **`MASCC_ANSWER=full`** in the hook's environment (section 7), the answer has one more top-level key beside an unchanged `hookSpecificOutput`:

```json
{"hookSpecificOutput": {"hookEventName": "PostToolUse", "additionalContext": "[mascc] 1 warning about parallel work in this repository:\n- [high] src/billing.rs: …"},
 "mascc": {"warnings": [{"id": "w-3f1c0a9e5b2d7c41", "severity": "conflict", "kind": "ww", "label": "changed the same code", "rank": "high", "tier": "ww", "delivery": "interrupt",
   "path": "src/billing.rs", "lines": [40, 58], "symbol": "post_entry",
   "other": {"task": "reviewer/work/42", "agent": "reviewer", "title": "Move billing to the new ledger", "for": "Alice", "state": "uncommitted"}, "text": "src/billing.rs: reviewer (for Alice; …) is also changing …"}]}}
```

- `mascc.warnings` is **always there** under the switch, `[]` when the answer delivers none, also when there is no `hookSpecificOutput` at all (`{"mascc":{"warnings":[]}}`: nothing to say, a repository mascc is not set up in, an event not recorded), so that a host can tell "no warnings" from a mascc without the switch. Not for `WorktreeCreate`/`WorktreeRemove` (plain text, section 6) or a failed hook (`MASCC_STRICT`).
- It lists exactly the warnings this answer delivered (and marked delivered), one object each, also those the text shows grouped as one message, in delivery order; notes that are no warning (the shared-checkout note, the note after a pause, a lease's `deny`) are not in it. Each object is [schemas/warning.json](schemas/warning.json): `id`, `severity` (the host's), `kind` (the finding id, or `branch`, `refresh`, `checkpoint`, `landing`, `arrival`), `label` (the kind in plain words), `rank` (mascc's own severity, as the text's `[high]`), `tier` (the tier class), `delivery` (its level), `path`, `lines` (this work's lines it is about, `[start, end]`, or null), `symbol` (when judged by symbols), `other` (`task`, `agent`, `title`, `for`, `state`, `paused`, `host`, `work`; null when no other work is known, or several: an arrival note's are in `arrival`, "Arrival notes" above) and `text` (the warning as the agent reads it alone, without its bullet and severity, with the commands taken out as in `additionalContext`).
- `other.task` is the other work's task key exactly as given to `workspace attach --task` (an attached work has it also when its hooks have no `MASCC_TASK`) or as `MASCC_TASK`, the same on every host whose store has the work; `other.host` is the host that continues it now and `other.work` its global id `<host>:<id>` ([distributed.md](distributed.md#another-hosts-work-in-a-warning)); data only: no agent-facing text names it (an attached work is named by its agent and labels, [store.md](store.md) §7.4). `other.state`: `uncommitted`, `committed`, `prepared` (`mascc prepare` recorded it), `landed` or `abandoned`. `other.paused`: null, or, while its host holds it (`workspace hold`, [store.md](store.md) §5.2 "Held"), `{"reason", "since", "until"}`.
- **The id** is stable per (this work, the other work, kind, path, place): `w-` and 16 hex digits of the SHA-1 of those five, a work being its task key (else its global id `<host>:<id>`, [distributed.md](distributed.md#ids-and-clocks), so that every host names the same clash the same), the other side without another work being `commit:<its first commit>`, and the place being the symbol when known, else the lines, else nothing. A repeat of the same conflict has the same id; a new one a new id. It changes when the place does (this work's lines there move or grow, another symbol), or the kind, path or either work. `mascc prepare --json` gives its findings as the same objects (`warnings`, [cli.md](cli.md#mascc-prepare)), with the ids their warnings have when the landing check queues them, so a host can match a landing check's finding with a warning it saw; a finding judged at other lines than the live warning (the landing check's lines are in base coordinates) has another id.
- **The host's severity** is separate from mascc's severity (`rank`) and from the tier, and errs toward `awareness`: a false `conflict` costs a model turn on both sides. `conflict`: the works must settle something; `awareness`: someone read or is editing nearby, adjust without a message.

| Kind (tier class) | `conflict` when | else |
|---|---|---|
| `ww` (`ww`) | the same lines (overlapping ranges) or the same definition (judged by symbols) changed by both, the other work known | `awareness` (same file, other lines) |
| `ww` (`landed_over`): the target changed lines this work changed | always | |
| any kind at level `error` (`cannot_land`): this work can't land as it is | always | |
| `stale_read` (`stale_read`) | the other work landed (its change is on the target this work lands on) | `awareness`: a change not landed (uncommitted, committed or prepared) is in another checkout, not in the files this work read, even over the lines it read; where both works changed those lines, their `ww` is the conflict |
| `stale_read`, `refresh`, `dirty_read` (`uses`): a changed signature or removed name a line of this work uses | the other work known | `awareness` (another branch's change) |
| `write_skew`, `read_version_mismatch` (`breaks`), `phantom`, `duplicate`, `dirty_read`, `isolation_violation`, `opaque`, `branch`, `arrival`, notices | never | `awareness` |

  **One conflict per clash.** Each conflict may wake an idle session in a host, so one clash between two works gives each side one `conflict` id: two works that change the same lines, both uncommitted, have a `ww` each (`conflict`), and a read either made of the other's unlanded change is `awareness`. A shell call that edits a file reads it first: that read is judged with its write (the `ww`), not as a stale read of its own. A `uses` warning (a changed signature or removed name a line of this work uses) stays `conflict` with the other work uncommitted: it is about another place than the lines both changed (the use, not the definition), and so no second warning of one clash. *Test:* conformance `warning_claims.rs` `two_sessions_on_the_same_line_both_uncommitted_have_one_conflict_each_and_plain_text`.

  With the tiers off (`MASCC_TEST_TIERS`), the class is the warning's own (as with the tiers), not the delivery's. *Test:* conformance `host_answer.rs`, the schema in `spec.rs`.
- Without the switch, the answer is byte for byte as without this feature. With a server (`mascc serve`), the switch is part of the environment the server must share to run the event ([grpc.md](grpc.md#what-the-hook-does-with-a-server)); otherwise the hook handles the event itself. In a clone joined to a coordinator on another machine (section 10), `mascc.warnings` is `[]` ([gaps.md](gaps.md#hooks)).

### The feed and the hook

A hook's answer reaches an agent only during its turn; a host whose session sits idle between turns reads the same warnings from outside any hook with `mascc findings` ([cli.md](cli.md#mascc-findings), the findings feed). How the two relate, so that nothing is shown to the agent twice or lost:

- **The hook alone delivers.** A warning is queued for a work until a hook of the work delivers it (marks it delivered, and puts it in that answer's text and, under `MASCC_ANSWER=full`, `mascc.warnings`). Reading the feed marks nothing: what the feed lists, the agent still gets from its hook, at its delivery level (`interrupt`: its next prompt or tool call; `digest`: its next natural break). A host that wakes an idle work with a prompt of its own need not retell what the feed showed: the prompt's hook delivers the `interrupt` ones ("Warning delivery", "At a prompt"), and the feed's `gone` then lists them as `delivered`, even when the agent answers without a tool call.
- **A host wakes, it does not retell.** A host that wakes an idle session because of a feed warning should not put the warning's `text` in the prompt it sends: the hook of that prompt (`UserPromptSubmit`) delivers it to the agent when it is at `interrupt` (a `digest` one, at its first tool call after a break), and a prompt that repeats it shows it twice. The host may say why it woke the session in its own words (it has the warning's `label`, `path` and `other`; for example "main changed src/billing.rs, which you changed: check it before you go on", which makes the agent's first step a tool call), and show the warning to people as it likes. A woken agent that answers without a tool call has had the `interrupt` ones all the same.
- **A work's next session.** The queue is the work's, not one session's. A top-level session's first event in a workspace takes over the undelivered warnings of the workspace's open work queued for its sessions that are no longer live (ended by `SessionEnd`, by a re-attach, or superseded), one copy each, with the same ids; so a warning queued for an attempt's session reaches the next attempt's session (a new session id after `workspace attach` of the same task) at its first prompt or tool call, once, and the feed's `gone` then lists it as `delivered`. A re-attach ends the attachment's earlier sessions (`end_reason` `reattached`), and in an attached workspace a new session's first event supersedes the work's other sessions with no call in flight (`superseded`): a harness that changes its session id (Claude Code's when its transcript restarts) sends no `SessionEnd` for the old one. A session mascc ended so is live again at its next event (a host that sends one session id across attempts loses nothing); one that comes back after it was superseded is, with the newer one, one of two live sessions. Two live sessions of one work (a shared checkout) keep their own queues: each gets its copy. *Test:* conformance `host_harness.rs` `a_work_s_queued_warning_follows_it_to_the_next_attempt_s_session`, `a_new_session_of_an_attached_work_takes_over_its_queue_and_a_reused_session_id_survives_a_reattach`.
- **Same ids.** A feed warning has the id its delivery has in the hook's answer, so a host matches the two: an id in an answer is delivered; an id in a later feed read's `gone` (`delivered`) was delivered by a hook the host did not read (another session of the work); `withdrawn`: mascc took it back before delivery (moot), so the agent never sees it, and neither should a host act on it.
- **Nothing lost between reads.** The cursor is a position in the store: what is queued (or delivered) after a read has a later position, so `--since` the read's cursor gives it, whether a hook ran in between or not.
- A host that wants only conflicts reads `severity`: `conflict` (the table above). A work that lands over lines another work changed queues that work the landing check's finding at once (`landed_over` or, at level `error`, `cannot_land`: it can't land as it is), so the other work's feed has it before its agent's next turn or its `prepare`. *Test:* conformance `findings_feed.rs`.

## 4. Time budget

| Limit | Value | Source |
|---|---|---|
| Hook timeout (set in the harness settings) | 10 s; 120 s for `WorktreeCreate`/`WorktreeRemove` | `timeout` in the hook entry. Claude Code and Codex kill or drop a hook past it; Codex drops it silently. |
| Start a sync only if the hook process has run less than | 4000 ms | `MASCC_HOOK_SPENT_MS` (a non-negative number of ms) |
| A sync may take | min(3000 ms, 10 s − 2 s − time already spent) | `MASCC_SYNC_BUDGET_MS` overrides the 3000 ms |

These limits measure elapsed time (a monotonic clock): `MASCC_NOW` does not change them.

When a sync is not started or does not finish in time, nothing is changed in the workspace, and the next answer says why and what to run (`git merge --autostash <target>`).

A landed warning queued while `automation.sync` is `auto` announces the sync (`mascc will bring <target> into your workspace at the next step, …`) and is held for it: no delivery before the step's sync was tried gives it. The sync's own message answers it (it is marked superseded, never delivered) when the merge brings in its commit. A warning held so that is queued after the step's sync began (a `mascc check --warn` that read the workspace before the merge and queues what it found while the sync runs) is not delivered with that sync's message either: it waits for the next step, whose sync answers it, or merges what it is about. So the answer that says `mascc merged <target> into this workspace` never also tells the agent to merge the target itself. *Test:* conformance `sync.rs` `auto_a_landed_warning_queued_while_the_sync_runs_is_not_delivered_with_the_syncs_message`.

While another tool call runs in the workspace (a `PreToolUse` with no Post yet, of any session there, this one's too: a parallel call or one beside a subagent; for at most 30 s for a short tool such as Read or Edit, 10 minutes for another), the automatic sync writes nothing: it is skipped (`refresh_skip`, `reason: "in_progress_op"`, `detail: "another tool call is running in this workspace"`, `busy`: that call's tool, `retry: true`), the agent is told at once what changed and that mascc will merge at the next step, and the next step of the work tries again. This is checked before the sync starts and again once the merge is worked out, right before its first write, so that a call that started meanwhile (which may be running `git merge` there) is not written under. The sync never waits for the call: it holds no hook past its budget. *Test:* conformance `merge_lock.rs` `an_agents_own_call_in_flight_holds_back_its_syncs_writes_until_it_ends`, `sync.rs`.

**A call that starts during the writes.** The sync's writes (`read-tree -u`, `update-ref`, `read-tree` of the index, about 100 ms) come after that last look. The sync marks them with the file `mascc-sync-writing` in the workspace's git directory, put there *before* the last look and removed when the writes end (a mark older than 10 s is a crashed sync's, and is ignored). The `PreToolUse` of a call that may write (`Bash`, `Edit`, `Write`, `MultiEdit`, `NotebookEdit`, Codex's `apply_patch`), once its call is recorded (so the last look sees it), waits while the mark is there, at most 3 s and never past the hook's store deadline (its timeout less 2 s), then answers: so the call starts after the writes, never under them. A call it waited for has its files before the call taken again (the sync changed them). If the wait times out, the call goes ahead (the hook never fails the agent). With no sync writing, this costs finding the git directory and one `stat` of the mark (about 12 µs at p50 and 25 µs at p95; the whole `PreToolUse` of a `Bash` call measured p50 6.8 ms with it and without it). Other tools (`Read`, `Grep`, …) never wait. In a clone joined to a coordinator on another machine (section 10), the clone's hook does the same, with the mark in the clone's git directory. *Test:* `merge_lock.rs` `a_call_that_starts_during_its_syncs_writes_waits_for_them`.

**Background shells.** A shell the harness runs in the background gets its `PostToolUse` at once while it keeps running, so it is not a call in flight. No payload gives its process. mascc tracks it from what the harnesses say:

| Harness | Started | Ended |
|---|---|---|
| Claude Code | a `Bash` call whose `tool_response` has `backgroundTaskId` (with `run_in_background`, or a command the user or a timeout sent to the background) | `TaskStop` (older: `KillShell`, `KillBash`) of it (`tool_input.task_id`, `shell_id`); a `TaskOutput` (older: `BashOutput`) of it whose `status` (or `task.status`) is `completed`, `failed`, `killed` (or another end); the `<task-notification>` Claude Code writes to the session's transcript (`transcript_path` of the starting call) with its `<task-id>` and a `<status>`, read from where the transcript ended when the shell started; the session's end (`SessionEnd`; a top-level session's also ends its subagents') |
| Codex | a shell call whose response says `Process running with session ID N` | a `write_stdin` with `session_id` N whose response says `Process exited with code`; the session's end |

The hook keeps one file per shell under `mascc-shells/` in the workspace's git directory, written at the starting call's `PostToolUse` before the call is recorded as ended (so a sync looking at calls, then at shells, never misses both). A `TaskOutput` showing it still running renews it. While a shell of any session in the workspace runs, the automatic sync writes nothing, checked with the calls in flight both before the sync starts and right before its writes: skipped (`reason: "in_progress_op"`, `detail: "a background shell is running in this workspace"`, `busy: "Bash"`, `retry: true`), and the agent is told at once (`… a background shell (\`<command>\`) is still running in it`), as for a call in flight. **Bound**: a shell nothing was heard of for 10 minutes (since it started, or since a `TaskOutput` showed it running) no longer counts, and its file is removed, so that a shell whose end mascc missed can't hold the syncs back forever. *Test:* `merge_lock.rs` `an_agents_background_shell_holds_back_its_syncs_writes_until_it_ends`. The whole hook SHOULD finish in well under 1 s when no sync and no landing runs: landings and other slow work run in `mascc daemon`, started in the background (`daemon.md`).

## 5. A hook never fails the agent

- Exit code 0 and empty stdout when: stdin is not JSON; `cwd` is not in a git repository; mascc is not enabled for the repository (its state directory does not exist); the policy file is invalid (the default policy is used, and the error is logged); any internal error.
- Internal errors are appended to `<state dir>/errors.log` (one line: ISO time, message, stack). Without a known state directory: `$HOME/.mascc/errors.log`.
- The hook's own code fails to load, or throws past its handler: logged as above, one line on stderr, exit 0 (for `WorktreeCreate`/`WorktreeRemove`: exit 1, section 6). The same rule holds for a panic.
- A git older than mascc needs (git 2.38; [cli.md](cli.md) "Requirements"): the hook records nothing and syncs nothing (exit 0). The first such event logs one line in `errors.log` ("mascc needs git 2.38 or newer …, and the git on PATH (<path>) is <version>; … The hook does nothing until then."), and the first `SessionStart`, `UserPromptSubmit` or `PostToolUse` tells the agent once, as `additionalContext`: "mascc is not running here: <the same sentence>. Until then mascc checks and syncs nothing in this workspace; tell the user." Both happen once per state directory and git version (`<state dir>/git-too-old`); with a new enough git, the hook works again, and a later old git is said again. The version is read from `$MASCC_HOME/git-version` while the git binary is unchanged, so the hook starts no process for it.
- **A busy store costs only the step it refused.** The event's own store transaction is all or nothing: refused (its write lock stayed busy past the hook's wait, [store.md](store.md)), nothing of it is recorded, and the hook answers nothing. The steps after it (the sync, the boundary, the on-done landing, the lease note, the run time in `notification.hook_ms`) each commit on their own; one the store refuses is logged in `errors.log` and adds nothing, and the answer still carries everything the earlier steps took. So a warning marked delivered is always in the answer the hook printed, and one whose delivery the store refused stays queued for a later event. A sync that merged when the store then refused to record it (its `refresh` event and its queued message) is still said in this answer, as the warnings block with that one line (`- [<severity>] mascc merged <target> into this workspace …`): the workspace has the target whether or not the store recorded it, and the agent must not keep working against the old code. What the store refused is kept in `<state dir>/sync-unrecorded/` (one JSON file per sync) and recorded by the next hook event of the repository whose store takes it (or the next SDK call, or forwarded event, [sdk.md](sdk.md) `sync()`), before that event reads anything; each record is claimed (renamed) by one caller first, so it is recorded once: the `refresh` event, the advice it answered marked superseded, and its message as delivered at the call whose answer showed it (with that hook's run time), so it is not said again.
- mascc never blocks a call except by `permissionDecision` from a path rule's lease.
- A slow step (a sync, a landing) is bounded by section 4 or moved to the daemon.
- With a server (`mascc serve`), the hook sends its event to the server's `Hook` call when a server answers within 50 ms, and handles it itself otherwise; a sent event is never sent again ([grpc.md](grpc.md#what-the-hook-does-with-a-server)).

## 6. `WorktreeCreate` and `WorktreeRemove`

Installed only with `mascc setup --workspaces` (Claude Code). These events *replace* Claude Code's own workspace creation, so they are not silent:

- `WorktreeCreate`: creates a workspace and a branch for `name` (from the integration branch), records it, and prints its **absolute path on one line** on stdout (plain text, not JSON). Exit 0.
- `WorktreeRemove`: removes the git worktree at `worktree_path` (and its branch if it has nothing unlanded). Prints nothing. Exit 0.
- On failure: `mascc: <event>: <message>` on stderr and **exit 1** (Claude Code then reports the failure).
- In a repository where mascc is not enabled, the workspace is still created (on a new branch from the current branch), and nothing is recorded.

## 7. Environment variables read by `mascc hook`

| Variable | Meaning |
|---|---|
| `MASCC_HOME` | mascc's home (default `~/.mascc`); the state directory is under it (`store.md`). |
| `MASCC_AGENT` | A label for the session (stored on its first event). |
| `MASCC_OWNER` | The person (or party) the session works for, as the harness names them; mascc trusts it (local mode). Recorded for the top-level session (lifecycle event `Owner`, when it changes). Sessions of one owner in one workspace are one party: they share its open work, and are never "another agent in this same checkout" to each other (no shared-checkout note, no same-file notice between them, no `isolation_violation` `shared_workspace` finding). A session with no `MASCC_AGENT` is named by its owner in other agents' warnings, and a workspace with no user yet gets the owner as its user, so the envelope says `user <owner>` to other users' agents. Sessions of different owners in one checkout are other agents, as without it. A session of the same owner does not hold back the sync of another (`automation.sync auto`, and the SDK's `sync()`) or its end-of-turn landing (`on-turn`, `on-done`) once it is quiet: no event for 2 s and no tool call in flight (a `PreToolUse` with no Post, for at most 10 minutes). A harness that runs no hooks may never say a turn ended (the Codex SDK); before, such a session held the other one back for two hours. Another owner's session, or one with no owner, still holds them back until it ends, its turn ends (`Stop`), or two hours pass. |
| `MASCC_TASK` | The task name of the work (a reservation). In an attached workspace without it: the task it was attached for. |
| `MASCC_REPO` | A directory of the repository whose store records the event (a host that runs the agent in a directory of its own: an attached workspace, [store.md](store.md) §7.4). Set: the repository is found from it, not from `cwd`; the event's workspace is `MASCC_WORKSPACE`'s, else the workspace of that repository containing `cwd`; when there is none (a `cwd` outside the repository's workspaces, an attachment that was closed), the event is not recorded (exit 0, no output), and never in the main checkout. Unset or blank: the repository containing `cwd`. A `cwd` in a repository mascc is not set up in, without `MASCC_REPO`, records nothing (as always). |
| `MASCC_WORKSPACE` | The id of the event's workspace ([store.md](store.md) §7), when a harness or a sandbox knows it (from `workspaces.register`, `RegisterWorkspace`, `mascc workspace attach` or `mascc workspace list`): the hook then records the event in that workspace, whatever its `cwd`. In an attached workspace the paths of the payload are taken relative to its directory (the `cwd` is that directory or below it), and only its own files are recorded: a read or write outside it (the agent's memory, a reference checkout, the repository's own checkouts) is not recorded and makes no finding. An attached workspace whose attachment was closed (`land --record`, `abort --task`, expiry): nothing is recorded. In an attached workspace the hook starts no process that outlives it (no background runner, no branch fetch, no publishing process: its state is published in the hook itself, once per batch of tool calls: the PostToolUse of a call that may have written (any tool but `Read`, `Grep`, `Glob`, `LS`, `NotebookRead`, `WebFetch`, `WebSearch`, `TodoWrite`, `ToolSearch`; a generic `other` may have written whatever its name) publishes in a session that has not sent a PostToolBatch yet, and in one that has only marks the state unpublished, for its PostToolBatch to publish; a state left unpublished (a batch cut short) is published at the next event other than a tool call of such a session; Stop, SubagentStop and SessionEnd always publish; nothing else does. *Test:* conformance `attached.rs` `attached_work_publishes_once_per_batch_and_not_for_reads`), and with `MASCC_REPO` it does not offer the event to `mascc serve`. `MASCC_REPO` and `MASCC_WORKSPACE` win over both the process's directory and the payload's `cwd`, which may spell the attached directory through a symlink (`/tmp/x` attached, `/private/tmp/x` in the payloads on macOS, or the other way: conformance `attached.rs` `a_payload_cwd_may_spell_the_attached_directory_through_a_symlink`). Unset or blank: the workspace is found from `cwd`: the clone that contains it, else through the `git-worktree` kind (the worktree that contains `cwd`; else the one the repository was found in). An id the store doesn't know is logged to `errors.log`, and the workspace is found from `cwd`. |
| `MASCC_ANSWER` | `full`: the answer also carries the warnings it delivered as data, `"mascc": {"warnings": […]}` beside `hookSpecificOutput`, always (section 3, "The answer for a host"). Anything else, unset or blank: the harness's answer alone. |
| `MASCC_STRICT` | `1`: a `MASCC_REPO` that is not a repository where mascc is set up, or a `MASCC_WORKSPACE` the store does not know, is an error: exit 1 with one line on stderr (`mascc hook: MASCC_WORKSPACE=<id> is not a workspace of this repository`; `mascc hook: MASCC_REPO=<dir> is not a repository where mascc is set up: <cause>`, the cause as in "Not set up" below, or `not inside a git repository`), nothing recorded, never a fall back to `cwd`. Anything else: as without it. |
| `MASCC_MACHINE` | The machine (or sandbox) id: the event's workspace found from `cwd` is this machine's ([store.md](store.md) §7). Unset or blank: `local`. |
| `MASCC_SERVE` | `off`: don't try `mascc serve`'s socket; handle every event in the hook ([grpc.md](grpc.md#what-the-hook-does-with-a-server)). |
| `MASCC_SYNC` | `auto`, `advise` or `off`: overrides `automation.sync` for this process. |
| `MASCC_DEBUG_CAPTURE` | `1`: store every raw payload (up to 1 MiB; also on with `mascc debug capture on`). |
| `MASCC_DAEMON` | `off`: do not start the background runner. |
| `MASCC_HOOK_SPENT_MS`, `MASCC_SYNC_BUDGET_MS` | Section 4. |
| `MASCC_HARNESS` | `claude-code`, `codex` or `generic`: the harness, as `--agent` (section 8; `generic`: section 12). |
| `MASCC_NOW` | The event's time, in epoch ms: what the hook records (`ts_pre`, `ts_post`, `last_seen_at`, lease renewals) and compares (lease expiry, idleness, ages in warnings) ([cli.md](cli.md#general-rules)). Section 4's budget measures elapsed time with a monotonic clock and ignores it. |
| `MASCC_TEST_FAIL_AT` | **Test only** (not for users; no stability promise beyond the conformance suite). `files`, `ref` or `index`: every sync this process runs fails right after that step of its writes (the workspace's files updated; HEAD moved; the index rewritten), as a failing git command would there. The sync then restores the workspace exactly (files, HEAD, index, untracked files), records a `refresh_skip` with `reason: "failed"` and a `detail` that starts with `test failure after the <step> update` and ends with `; the workspace was restored`, and advises the merge as for any failed git step. Any other value is ignored. crates/conformance/tests/sync.rs. |
| `MASCC_TEST_SYNC_PAUSE_MS` | **Test only** (not for users; no stability promise beyond the conformance suite). A positive number of ms: every sync of a git checkout this process runs (the automatic sync of a hook, a clone's merge on its machine) pauses once its merge is worked out, before its writes: it puts the file `mascc-test-sync-paused` in the checkout's git directory and waits until the file is gone (the test removes it) or that many ms have passed, never past the sync's budget, so that a test can start a tool call between the sync's checks and its writes. Anything else is ignored. crates/conformance/tests/merge_lock.rs. |
| `MASCC_TEST_SYNC_PAUSE_AT` | **Test only** (not for users; no stability promise beyond the conformance suite). `writes`: the pause of `MASCC_TEST_SYNC_PAUSE_MS` is in the sync's writes instead (the write phase marked, its last look at calls in flight done, before its first write), so that a test can start a tool call during the writes. `delivery`: the pause is in the hook instead, after its sync (merged and recorded), before the delivery of that step (the file in the workspace's git directory), so that a test can queue warnings in between. `notify`: the pause is in `mascc check --warn` instead, once its reports are made, before it queues their warnings (the file in the git directory of the checkout it runs in). Anything else: before the writes. |
| `MASCC_TEST_BUSY_AFTER` | **Test only** (not for users; no stability promise beyond the conformance suite). `sync`: once a sync of this hook process has merged (its git steps done, before it records anything), every store write transaction of the process fails at once as on a busy store whose wait had run out (section 5). In `mascc serve`, the same for the rest of that SDK call's sync step (`Sync`, `Observe`), or of that forwarded event (a clone's merge recorded by the coordinator). Any other value is ignored. crates/conformance/tests/sync.rs, tests/machines.rs. |
| `MASCC_TEST_TIERS` | **Test only** (not for users; no stability promise beyond the conformance suite). `off`: warnings are delivered as before the tiers: every kind at its `signals.delivery` level (`interrupt` when unset), one message per warning, nothing marked moot, no ceiling. Anything else: the tiers. The conformance sandboxes set it, so that the tests of what a warning says don't depend on when it comes; crates/conformance/tests/tiers.rs unsets it. |
| `MASCC_TEST_LOG_FORMAT` | **Test only** (not for users; no stability promise beyond the conformance suite). A positive number: the process's log format ([distributed.md](distributed.md) §3 "Versions"): it writes its log batches and `state` entries as that format and reads batches up to it, as a release of that format would. Anything else: the build's. crates/conformance/tests/log_format.rs. |
| `MASCC_TEST_ARRIVAL` | **Test only** (not for users; no stability promise beyond the conformance suite). `off`: no arrival notes ("Arrival notes"), whatever `signals.arrival` says. The conformance suite's sandboxes set it, so that the tests of what other warnings say are not about who else works in a directory; `arrival.rs` unsets it. |
| `MASCC_TEST_NEWS_DELAY_MS` | **Test only** (not for users; no stability promise beyond the conformance suite and the bench). Holds back what an agent learns about other works, to emulate agents in separate sandboxes whose news arrives late (the bench's `--delay`). A positive integer of ms; unset, `0` or anything else: no delay, and every answer is as without it. Also read by every command (`mascc land`, `mascc diff`, the runner). **News** is what mascc tells an agent about another work's activity; with the delay it is shown only once that activity is at least the delay old ("now" is `MASCC_NOW`'s): (1) a queued warning is delivered (hook, SDK `observe`/`invalidations`) only from the time of the call it names as its source plus the delay (a peer's write, also when the reader's own later read queued it), or, without a source call, from its queuing time plus the delay (a landing's warnings, findings, dirty reads); (2) the automatic sync (`automation.sync auto`, at hook time and in `observe`) brings in the target as it was before every landing mascc recorded (`commit_rec`, landed or partial) that finished less than the delay ago, so a landing is neither merged nor announced before then (a target moved outside mascc is seen at once); (3) a look at peers' uncommitted changes (`mascc diff --uncommitted`, the SDK's `read`) does not see a peer's file while the peer's newest recorded write to it is younger than the delay. **Not news, never held:** the agent's own activity: its sync's warnings (`refresh`), checkpoint notes, its automatic landing's result (`landing`), and the findings the landing check queued for the work whose landing it was checking (queued between that check's start and end); the landing check itself (`mascc land`, `check`, the SDK's `validate`, `prepare`, `commit`), which reads git and the store as without the setting: late news can delay a warning, never let a landing through; write leases (`deny`/`ask`), which are locks, not news; an explicit sync (the SDK's `sync()`) and anything the agent runs itself (git, reading a peer's file by its path); the shared-mode note (one checkout has no other version to wait for); the read-side commands for people (`log`, `status`, `sessions`, `contention`, `metrics`, `history`); and the `invalidate` events of `mascc serve`'s watch, which keep the store's revision order. A held warning stays queued and counts as queued. crates/conformance/tests/news_delay.rs. |
| `MASCC_SERVER`, `MASCC_TOKEN`, `MASCC_CA` | In a clone joined to a coordinator on another machine (section 10): the coordinator's address, the bearer token and the CA file its forwarding process uses, instead of the ones the clone keeps (its config's `server`, `<git dir>/mascc-token`, `<git dir>/mascc-ca.pem`). |
| `MASCC_TRACE_DIR` | The trace directory of the workspace (section 11): the hook reads a `Bash` call's trace there at its PostToolUse, for a workspace of any kind; `mascc trace exec` writes it. Unset or blank: only a kind with traced access traces (the `sandbox` kind, section 11). |
| `MASCC_SANDBOX_TRACE` | Whether a workspace of kind `sandbox` traces its shell calls (section 11): `on` (also `1`, `true`): always, even where strace is not found (`mascc trace exec` then runs the command untraced and its header says why); `off` (`0`, `false`): never. Unset or anything else: when this machine has the tracer (Linux, with `strace` on the PATH or `MASCC_STRACE` naming it). |
| `MASCC_CALL`, `MASCC_STRACE` | Read by `mascc trace exec`, not by the hook (section 11): the tool call's id when the harness can set it per call; the strace program. |
| `MASCC_FORWARD_LINGER_MS` | In such a clone: how long its forwarding process stays after the last hook event (default 600000, 10 minutes; it keeps the news cache meanwhile). |
| `MASCC_FORWARD_CALL_MS` | In such a clone: how long one `Forward` or `News` call of its processes may wait for the coordinator's answer (default 30000, 30 s; a positive number of ms, anything else: the default). Past it the call failed, as if the coordinator were down, and the forwarding process tries again on a new connection. |
| `MASCC_TEST_HOOK_TIMEOUT_MS` | **Test only** (not for users; no stability promise beyond the conformance suite). A number of ms greater than 10000: the hook timeout the hook's own limits are taken from (section 4: the store deadline, the timeout less 2 s, which also caps the sync's budget; and how long the hook waits for `mascc serve`'s answer), instead of 10 s. Anything else: 10 s. The trace replayer sets it (with `MASCC_SYNC_BUDGET_MS` and `MASCC_HOOK_SPENT_MS`) when a trace did not record them: a replay has no harness to kill the hook, and a loaded machine must not change what it decides. crates/conformance/src/replay.rs. |
| `MASCC_TEST_PUBLISH_INTERVAL_MS` | **Test only** (the conformance suite and the bench). A clone publishes its state at most once per this many ms, instead of `workspaces.publish_interval` ([store.md](store.md) §7.1); `0`: at every write, in the hook itself (so a test does not depend on the background process's timing). Not a number: ignored. |
| `HOME`, `NO_COLOR` | Usual meaning. |

### Not set up

Where mascc looks for a repository's state is `$MASCC_HOME/repos/<key>`, `MASCC_HOME` unset or blank: `$HOME/.mascc`, and `HOME` unset or blank: `/.mascc` ([store.md](store.md) §1). A host that starts mascc with another environment than the one `mascc setup` ran in (most often: no `HOME` at all) finds the repository not set up. So every error that says a repository is not set up, for a host or a person, keeps its first clause as it was (scripts match it) and adds, after `: `, where mascc looked and the likely cause, the first that applies:

| Cause | Text |
|---|---|
| `HOME` unset (`MASCC_HOME` unset), and `/.mascc` missing | `no mascc state directory (HOME is not set; looked in /.mascc)` (`HOME` set but empty: `HOME is empty`) |
| `MASCC_HOME=/x` set, and `/x` missing | `no mascc state directory (MASCC_HOME=/x does not exist)` |
| `HOME=/h`, and `/h/.mascc` missing | `no mascc state directory (/h/.mascc does not exist)` |
| The state directory `<home>` exists, but holds nothing for this repository | `no state for this repository under <home>/repos (looked for <key>; run `mascc setup`)`, with `HOME is not set; ` or `MASCC_HOME=/x; ` before `looked for` when the home came from those |

The errors that carry it: the hook under `MASCC_STRICT=1` (`mascc hook: MASCC_REPO=<dir> is not a repository where mascc is set up: <cause>`, exit 1), `mascc workspace attach` (`mascc workspace attach: mascc is not set up in <repo> (run `mascc setup` there): <cause>`, exit 2), and every command that needs a set-up repository: `findings`, `land`, `prepare`, `abort`, `status --task`/`--all`, `workspace hold`, … (`mascc: not enabled for this repo (run `mascc setup`): <cause>`, with the command's exit code). `mascc status` (exit 0) prints the cause on the line after `mascc is not enabled for this repository: run `mascc setup`.`, and `status --json` has it as `not_enabled` (null when enabled). mascc makes no state directory to say this: no command creates `$MASCC_HOME` except `setup` (and the SDK's `open` with `create`), and a cache (`git-version`) is kept only in one that exists. *Test:* conformance `not_set_up.rs`.

## 8. Which harness sent the payload

The harness decides how the payload is read (`turn_id` → `prompt_id`), how the answer is adapted (section 3), and how a shell's success is judged. mascc decides it in this order:

1. `--agent <kind>` on the command line (`claude-code`, `codex`, or `generic`: a host's normalised event, section 12). `mascc setup` writes it into every hook command it installs, for every harness (and `worktree new` adds it when it copies a hook command that lacks it).
2. Else `MASCC_HARNESS=<kind>` in the hook's environment (`MASCC_HOOK=1 MASCC_HARNESS=codex … hook`), with the same meaning. `--agent` wins when both are set.
3. When either names the harness, that is the harness: nothing is guessed from the payload, and the kind stored on the session does not carry over.
4. An unknown kind (in either) is one line on stderr, `mascc hook: unknown harness '<kind>' (…)`, and the hook does nothing: exit 0, no output, nothing recorded.
5. Neither given (a hook command installed by an older version, or by hand): the fallback guess. The payload is Codex when any of these is true: `transcript_path` is `null`; `turn_id` is a string; `tool_use_id` starts with `exec-`; `tool_name` is `apply_patch`. Else, when the session is already stored with `agent_kind = 'codex'`, it stays Codex (a lifecycle event has none of the signs above). Else Claude Code.

The kind is stored on the session (`session.agent_kind`) and updated at each event.

The code is crates/stig/hooks: `payload.rs` `agent_from_payload` (the guess) and `settings.rs` `hook_command` (the installed command).

## 9. In a clone

A hook whose workspace is a clone (kind `clone`, [store.md](store.md) §7.1) does what it does in a worktree, and two
things more, because the other workspaces learn about the clone only from its work-in-progress ref:

- **It publishes, without waiting for the network.** At PostToolUse, PostToolUseFailure and PostToolBatch, the hook
  records a request and returns; the clone's background process (`mascc workspace publish --background`, started by
  the hook when none runs) pushes the clone's state to `refs/mascc/wip/<workspace id>` on the shared remote, at most
  once per `workspaces.publish_interval`, so within the interval plus the time of one push ([store.md](store.md)
  §7.1). At Stop, SubagentStop and SessionEnd (the end of a turn or a session) the hook publishes before it answers,
  and waits for it. Each git step of the publishing has 3 s; past that, or when the push fails, it is logged to
  `errors.log` and tried again. After mascc commits a checkpoint in the clone (`automation.boundaries: autonomous`), it
  publishes at once. With an interval of 0 (the test-only `MASCC_TEST_PUBLISH_INTERVAL_MS=0`) the hook publishes at
  every write itself, before the event's analyses.
- **It keeps the target in reach.** At PreToolUse, when the main checkout's target branch has moved past the clone's own
  branch of that name, the hook asks the background process to fetch it from the remote (it moves the clone's branch
  when that is a fast-forward, not checked out), unless the test-only news delay holds the landing back. The hook goes
  on with the clone's copy as the last fetch left it. The sync (section 4) fetches first when the clone lacks the tip.
- **It reads the others without the network.** The other clones' states are read from the main checkout's copies of
  their refs and from its read cache ([store.md](store.md) §7.1), not from the remote. In a clone, a PostToolUse after
  a write costs about what it costs in a git worktree (docs/changelog.md has the measurement).

**mascc's git hooks in a clone.** The git hooks `mascc setup` installs (section 1) are in the main checkout's git
directory, which its git worktrees share and a clone does not. A clone gets the same blocks in its own hooks directory
(`<clone>/.git/hooks`; post-commit, post-merge, post-rewrite, not post-checkout: a clone's own worktrees are not
workspaces): `mascc workspace new --kind clone` and the registering of a clone copy them, as the main checkout has them,
when it has them; `mascc setup` installs them in every clone of the repository on this machine too, and
`mascc uninstall` removes them from those. Where core.hooksPath points the clone's hooks elsewhere they are not written
(logged), unless that is the main checkout's hooks directory, which has them. So a commit, merge or rebase in a clone
runs `check --all --warn --quiet --coalesce` as one in a worktree does, in the background: in a clone, before it asks
for the check, it publishes the clone's state now (a push only when the state changed since the last one, one at a time
with the clone's other publishing), so the check reads the commit that asked for it. The check itself is the same
coalesced one ([cli.md](cli.md) `check --coalesce`): one at a time per target branch, worktrees' and clones' requests
together, logged in the state directory. *Test:* `hook_pileup.rs`, `merge_lock.rs` (with `MASCC_TEST_WORKSPACE_KIND=clone`),
`clones.rs` `a_clone_has_masccs_git_hooks_and_its_commit_is_checked_after_it_is_published`.

## 10. In a clone on a machine without the coordinator

A clone joined to a coordinator on another machine (`mascc workspace join`, [store.md](store.md) §7.2; its config names
the coordinator by `server`) is found from the event's `cwd` before anything else, and its hook never reaches the
network and never opens a store (there is none on its machine). For each event it:

1. **works out what only this machine can**: at PreToolUse of a tool, the files before the call (as section 2 does:
   pre-images, watched files, the files that differ from HEAD before a shell command it can't follow), kept in the
   clone's git directory until the call's PostToolUse; at PostToolUse, the call's reads, writes and searches, from that
   and the tool's response;
2. **answers from the news cache** (events that can carry text: PreToolUse, PostToolUse, PostToolBatch,
   UserPromptSubmit, SessionStart): the warnings the coordinator has queued for the session and the hook has not shown
   yet, as the hooks show them (the header, one line per warning, most severe first); the other text the coordinator
   left for the session (a lease note); and, once per outage, a note when the coordinator has not answered for 3 s:
   "[mascc] mascc's coordinator (<address>) has not answered for <n> s (<why>). Your work is recorded on this machine
   (<k> events waiting) and is sent when it answers again. Until then you are not told about other agents' changes:
   check with them, or wait, before you change code they may be using." Codex's answer is adapted as in section 3;
3. **queues the event** with the next sequence number of the workspace: its arguments, its payload, the clone's HEAD
   and branch, what step 1 worked out, the warnings it showed (they count as delivered when the coordinator applies
   this event), `MASCC_AGENT` and `MASCC_TASK`;
4. **asks the clone's background process** to publish (after the events of section 9) and starts it when none runs.
   That process is the forwarding process ([grpc.md](grpc.md) "The forwarding process"): it sends the queue in order,
   keeps the cache from the coordinator's `Watch`, and keeps trying while the coordinator does not answer.

The coordinator then records the event as this hook would have on its machine. What needs a wait for the network is
done from the cache or in two steps (grpc.md "The forwarding process"):

- **Write locks.** At PreToolUse the hook looks up each file the call writes in the cache's locks (the coordinator
  lists the paths another workspace's work holds under a `deny` or `ask` rule): a locked file is denied or asked for,
  with the reason the coordinator's machine would give. When the coordinator has not answered for 3 s the lock can't
  be checked and `lease.unreachable` decides (default `allow`: the write goes ahead, and the agent is told).
- **The automatic sync.** The coordinator judges whether a landing concerns the work; at its next PostToolUse or
  PostToolBatch the hook merges the target in place (as section 4 does, never fetching: the forwarding process
  fetched it), and its event says what it did. The agent is told at its next step.
- **The on-done landing.** At Stop, SubagentStop and SessionEnd the hook marks that the state must be published before
  the event is sent; the coordinator then lands the committed work as on its machine.

**In a sandbox** (kind `sandbox`, [store.md](store.md) §7.3) the hook is this one: the clone is joined through the
gateway's socket, so the forwarding process sends to the gateway, and its pushes and fetches go through the gateway's
remote helper. What the hook queues carries no identity the coordinator believes: the agent, the user and the machine
are the gateway's (`MASCC_AGENT`, `MASCC_USER` and `MASCC_MACHINE` in the sandbox change nothing). A sandbox's shell
calls are traced where the tracer is available (section 11).

**Its git hooks.** `mascc workspace join` installs mascc's git hooks in the clone (as section 9 says, with the
`mascc` that joined it). There is no store on its machine, so the check they ask for can't run there: in such a clone
`check --coalesce` publishes the clone's state and sends the queued events now (`mascc workspace publish`), and exits
(0; 1 when the coordinator did not answer: the background process sends them later). The coordinator, taking in a
published state of a clone (from `Forward` or `Publish`) whose HEAD (the state commit's parent) differs from the one it
had, runs `check --all --warn --quiet --coalesce` in its own checkout, in the background, coalesced with its own
checks, when its checkout has mascc's git hooks (as a commit there would). A clone's first state moves nothing; a write
that moves no HEAD asks for no check. *Test:* `machines.rs`
`a_commit_in_a_clone_of_another_machine_is_checked_by_the_coordinator`.

Not done for such a clone: boundary commits and readiness probes, steering at SessionStart. A warning arrives one
event later than on the coordinator's machine (the event that caused it is applied in the background), and is shown
once. The hook's time is about a local clone's or less (docs/changelog.md, 2026-11-25).

## 11. Traced access

A workspace kind may have the optional capability **traced access** (mascc-stig-core `WorkspaceKind::traced_access`): it gives capture the files every process of one tool call opened, read and wrote. A kind without it is captured exactly as sections 2 to 10 say. The `sandbox` kind has it where the tracer is available (Linux with strace; `MASCC_SANDBOX_TRACE`, section 7): its trace directory is `<git dir>/mascc-trace/` of its clone ([store.md](store.md) §7.3), and `mascc trace exec` run in the clone writes there by default. Where there is no tracer a sandbox works without it, as a clone. `MASCC_TRACE_DIR` (section 7) turns tracing on for a workspace of any kind, for trials and tests.

**The tracer (Linux).** The harness runs each shell command through `mascc trace exec -- <command>` ([cli.md](cli.md#mascc-trace)); for Claude Code, `CLAUDE_CODE_SHELL_PREFIX="mascc trace exec --"` in the sandbox does it. It runs the command under `strace -f --seccomp-bpf` (strace 5.3 or later; every process the command starts is traced; only the calls mascc needs stop the process: those that name a file, process events, and reads, seeks and maps of descriptors, not writes), and leaves in the trace directory a header (`<id>.json`: the command, its directory, its start, `MASCC_CALL`), the trace (`<id>.strace`) and, when the command ends, `<id>.done`. Why strace: it needs no capability in an ordinary container (a process may trace its own children: Docker's default seccomp profile allows `ptrace` from Docker 19.03 on Linux 4.8 and later), while fanotify needs `CAP_SYS_ADMIN` and eBPF needs `CAP_BPF` and `CAP_PERFMON` (or `CAP_SYS_ADMIN`) and kernel support the operator may not control. Where `ptrace` is refused (an older seccomp profile, gVisor's default platform), the container needs `--cap-add SYS_PTRACE`; without it the command runs untraced and the header says why. Not on macOS.

**Attribution.** At the call's PostToolUse the hook takes the call's trace: (1) the one whose `MASCC_CALL` is the call's `tool_use_id`; else (2) the oldest one not taken yet whose command contains the call's `tool_input.command` (spaces and line breaks ignored), started at or after the call's PreToolUse (2 s of clock slack); else (3) when exactly one trace not taken yet started since the call's PreToolUse (no slack), that one; else none, and nothing is guessed. Taking a trace renames it, so two hooks never take the same one; it is then removed. All the processes in a trace are the call's (strace follows the command's process tree). A command that runs on after its PostToolUse (`run_in_background`) is seen only up to then. A trace never taken is removed after a day.

**From the trace to reads and writes.**

| Traced | Recorded |
|---|---|
| a file outside every workspace (the toolchain, `/tmp`, caches outside the workspace) | nothing |
| a file in `.git`, a file `workspaces.trace_ignore` matches ([policy.md](policy.md)), a file git ignores (it never lands) | nothing |
| anything a `git` process did (git reads every file for `git status`; what it writes is git's, as for the commands section 2 does not watch) | nothing |
| bytes read with `read`, `pread64`, `readv`, offsets known (from `open`, `lseek`, `pread64`) | a read of the lines those bytes are in, of the version the call saw |
| a read whose offset is unknown (a descriptor from a parent process or a thread), a file mapped (`mmap`) or run (`execve`) | a read of the whole file |
| a file opened for writing, created, truncated, renamed onto, removed, renamed away | a write, only when its content changed: with its changed lines when the version before is known as text (the Pre snapshot, or HEAD's when it did not differ from HEAD before the call), else with unknown ranges (`detail.ranges: "unknown"`) |

- **The version read** is the file before the call when the call also wrote it (the Pre snapshot, or HEAD's as above; else unknown), else the file at PostToolUse.
- **No double counting.** A file the hook already recorded a read of (or a write of) from the tool call (section 2) gets no traced read (or write): the hook's ranges come from what the command means (`sed -n 5p` reads line 5), finer than the bytes a process read (sed read the whole file).
- The traced records have `detail.via: "trace"`, the first process's `pid` and its `program`. The call's `exec` access gets `opaque: false` and `traced: true`: its reads are known, so it no longer counts in the `opaque` finding.
- Traced reads then take part in stale reads, the resting rule and warnings like any read. Only `Bash` calls are traced (MCP tools run in other processes).

## 12. The generic input (a host's normalised events)

A host that runs agents under several harnesses (Codex, Cursor, OpenCode, …) often sees their events in a form of its own, not as Claude Code or Codex payloads. Rather than forge a harness's payload per harness, it sends `mascc hook --agent generic` (or `MASCC_HARNESS=generic`) one small JSON object per event: [schemas/hook-generic-input.json](schemas/hook-generic-input.json). mascc checks it, records it as the Claude Code event it means, and answers with [schemas/hook-generic-answer.json](schemas/hook-generic-answer.json). Everything else is as for a Claude Code event: the environment (section 7, `MASCC_REPO`, `MASCC_WORKSPACE`, `MASCC_AGENT`, `MASCC_TASK`, `MASCC_OWNER`, `MASCC_STRICT`, …), which workspace, the time budget, `mascc serve`, clones and attached workspaces, and what is recorded and warned about. The session's kind is `generic` (`session.agent_kind`); with a `harness` (below) status and another agent's shared-checkout note name it by its harness (`Builder (Cursor, 2m ago)`, `Another agent (Builder, Cursor)`), else `generic`. `setup` installs no generic hook: the host calls it.

```json
{"event": "pre", "session": "s-17", "call": "c-4", "tool": "read", "name": "view", "paths": ["src/app.py"], "lines": [[10, 40]], "cwd": "/w/app"}
```

**Input.** One JSON object; fields not listed are ignored (also ones named like a Claude Code payload's: `hook_event_name`, `tool_name`, … are never read).

| Field | Events | Meaning |
|---|---|---|
| `event` (required) | | `start`, `prompt`, `pre`, `post`, `batch`, `stop`, `end` |
| `session` (required) | all | The session id (non-empty). Always one top-level session: the generic shape has no subagents, so a `/` in it is kept (stored as `%2F`, and `%` as `%25`: `session.id`), never read as `<session>/<agent>` (section 2). |
| `harness` | all | The harness the host runs the session under, as people know it (`Cursor`, `OpenCode`, `Codex`): 1 to 40 characters, no control characters. Stored on the session (`session.harness`, the latest sent); status and the shared-checkout note show it in place of `generic`. |
| `cwd` | all | The agent's directory, as `cwd` of section 2; relative paths are taken from it. |
| `turn` | all | The user turn (`prompt_id`). |
| `call` | `pre`, `post` | The call's id (`tool_use_id`): the same at its pre and post. It names an open call of the session only (section 2, "A call's id"): ids numbered per session (`c-1`, `c-2`, …), the same in other sessions or on other hosts, or again in a resumed session, are fine. Without it, pre and post are paired by session, tool and input (section 2). |
| `tool` (required for `pre`, `post`) | `pre`, `post` | `read`, `write`, `exec`, `search` or `other`. |
| `name` | `pre`, `post` | The tool's own name: kept in the call's input (`tool_input.name`); for `other`, the call's tool name (default `other`; a name a Claude Code tool has, `apply_patch` or `Write`, means nothing more). |
| `paths` | `pre`, `post` | `read`, `write` (required, one or more): the files. `search`: where it searched (default `cwd`). |
| `lines` | `pre`, `post` of a `read` | One item per path: `[start, end]` (1-based, inclusive) or null (the whole file). Without it, every file is read whole. |
| `versions` | `pre`, `post` of a `read` | One item per path: the git blob id of the version read (40 or 64 lowercase hex digits), or null. It is the read's recorded version (`access.version_before`: what "read before it changed" is judged by). Without it, the file's version as mascc reads it; in a work with no directory (below), its last reported `state`'s, else its base's. |
| `state` | `post` | A work with no directory (below): its files after the call, cumulative. Elsewhere ignored (the directory is read). |
| `command` | `pre`, `post` of an `exec` (required) | The shell text. |
| `pattern` (required), `glob`, `found` | `search` | What it searched for, the files it was limited to, and (at `post`) the files it found. |
| `ok` | `post` | `false`: the call failed (default `true`). |
| `output` | `post` | An `exec`'s output; a failed call's error. |
| `calls` | `batch` | The ids of the batch's calls. |
| `reason` | `end` | Why the session ended. |

**What it is recorded as.** Each event is the Claude Code event in this table, so it records what that event records (sections 1 and 2) and answers what that event answers (section 3):

| Generic | Claude Code |
|---|---|
| `start` | `SessionStart` (`source: "startup"`) |
| `prompt` | `UserPromptSubmit` |
| `pre`, `post` | `PreToolUse`, `PostToolUse`; a `post` with `ok: false` is `PostToolUseFailure` (with `error`: `output`, else `failed`) |
| `batch` | `PostToolBatch` (`tool_calls`: `calls`; without `calls`, every call of the session with no post is closed) |
| `stop` | `Stop` |
| `end` | `SessionEnd` (`reason`) |
| `read` of a path | `Read` of `file_path`, with `offset` and `limit` from its `lines` (no lines: the whole file, past Claude Code's 2000 lines) |
| `write` of a path | `Write` of `file_path`: its changed lines come from the file at `pre` against the file at `post`, as for a Claude Code `Write`. A `post` with no `pre`, or a `pre` that came after the write, is diffed against what the work had before the call (section 2, "A write with no pre-image"): line precision all the same. |
| `exec` | `Bash` with `command`: the same shell analysis (reads, writes and searches it names, a command not understood watched; section 2); the write leases of the files it writes. With no `pre`, or for a command mascc can't follow (a `python3 -c` that edits a file), the files that differ from what the work had before the call are its writes, with their changed lines (section 2). A `command` that carries an `apply_patch` envelope (`*** Begin Patch` naming a file: Codex's `apply_patch` run as a command) is Codex's `apply_patch` call: writes of every file in it |
| `search` of a path | `Grep` of `pattern` in `path` (`glob`), `files_with_matches`; `found` is its `filenames` |
| `other` | a call of tool `name`, with `tool_input` `{"mascc_unseen": true}` and no files named: **checked for writes after the fact**, as an `exec` mascc can't follow is (section 2): its `pre` notes the workspace's state, and at its `post` the files that differ from what the work had before the call (in an attached workspace: its last published state) are its writes, with their changed lines, judged as any write (a same-lines `ww` with another work's write). So a host's edit tool that it did not map (OpenCode's `apply_patch` sent as `other`) is still seen; a read-only one (a web fetch, a plan update) costs what an `exec` that changed nothing costs. Its `paths`, if sent, are not read. Map an edit tool to `write` with `paths` all the same: its pre-image is then the file at its `pre`, not what mascc last knew (in an attached workspace, a change since the last publish by a call the hook did not hear of is attributed to the `other`), and a write lease can be checked at its `pre`. *Test:* conformance `host_harness.rs` `an_unmapped_edit_tool_sent_as_other_is_a_same_lines_conflict_with_a_claude_code_write` |

A `read`, `write` or `search` with several paths is **one call per path**, in the order of `paths`, with the ids `<call>#1`, `<call>#2`, …; its answer is the parts' answers merged (below). A `batch` that lists `<call>` closes all of them. A `pre` and its `post` must give the same paths.

**Answer.** For a valid event, exit 0 and always one JSON object on stdout (also when there is nothing to say, or mascc is not set up where the event happened):

```json
{"warnings": [{"id": "w-3f1c0a9e5b2d7c41", "severity": "conflict", "kind": "ww", "label": "changed the same code", "…": "…"}],
 "context": "[mascc] 1 warning about parallel work in this repository:\n- [high] src/billing.rs: …",
 "decision": "allow"}
```

- `warnings`: the warnings the answer delivered, as data: exactly the objects of `MASCC_ANSWER=full` (section 3, "The answer for a host"; [schemas/warning.json](schemas/warning.json)), with or without the switch. `[]` when none.
- `context`: the text a Claude Code answer carries as `additionalContext` for the same event (`""` when none). For a call with several paths, the parts' texts joined by a blank line.
- `decision` (`pre` only, always there): `deny` or `ask` when a write lease covers a file the call would write (section 3), with `reason`; else `allow`. Several paths: the strongest of the parts' (`deny`, then `ask`). mascc does not adapt `ask` to a harness: the host decides how to ask.
- Nothing else; no `hookSpecificOutput`. Under `MASCC_STRICT=1` (section 7) a repository or workspace that is not there is still exit 1 with its line on stderr and nothing on stdout.

**Bad input** is the host's bug, so it is an error, not ignored as a harness's malformed payload is (section 5): empty stdin, input that is not JSON or not an object, an unknown `event` or `tool`, a missing `session` (or `tool`, `paths`, `command`, `pattern` where required), a known field of the wrong type, `lines` with another length than `paths` or a range that is not `1 <= start <= end`, a `harness` that is empty, over 40 characters or has a control character: exit **2**, nothing on stdout, nothing recorded, and one line on stderr: `mascc hook: bad generic event: <what>`.

A host's sessions often differ from Claude Code's: one sends no `pre` at all (a `post` per ended call, a `batch` per model step), another's `pre` is a notice that may come after the write, another sends no `batch` (a call with no `post` stays pending until the session's next `batch`, `stop` or `end`), and each attempt of a task may be a new `session` with no `end`: the writes still get their lines (section 2) and the work's queue follows it to its next session (section 3, "The feed and the hook"). *Test:* conformance `host_harness.rs`.

### A work with no directory

A host that runs its agents in sandboxes mascc can't read (a VM, a container on another machine) attaches each task with
no directory: `mascc workspace attach --no-dir --repo <repository> --task <key> (--start | --base) …` ([cli.md](cli.md),
[store.md](store.md) §7.4). Its **host-side adapter** sends the agent's events to `mascc hook --agent generic` on the
host, with `MASCC_REPO` and `MASCC_WORKSPACE` (the attach's id): mascc never runs in the sandbox and never reads it.

- **Paths** are relative to the sandbox's checkout (`src/app.py`), and so is a relative `cwd`; without `cwd`, the
  checkout. With `--root <path>` (the checkout's path in the sandbox) the adapter may pass absolute paths under it
  (and a `cwd` under it); any other absolute path is outside the work and not recorded, and a `cwd` outside it is the
  checkout.
- **`state`**, read at capture from one command run in the sandbox: every file that differs from the attach's base,
  `{path, base, blob, hunks}` (the blob ids at the base and now, null for a side that doesn't exist; the hunks as
  `[oldStart, oldCount, newStart, newCount]`, `git diff -U0`'s numbers; [schemas/hook-generic-input.json](schemas/hook-generic-input.json)).
  The command, run in the checkout with `<base>` the attach's base, new files included through a throwaway index so the
  agent's own index is untouched:

  ```sh
  i=$(mktemp) && cp "$(git rev-parse --git-path index)" "$i" && GIT_INDEX_FILE="$i" git add -A -N &&
    GIT_INDEX_FILE="$i" git -c core.quotePath=false diff --no-renames --full-index -U0 --no-color <base>; rm -f "$i"
  ```

  Each `diff --git a/<path> b/<path>` is one file; its `index <base>..<blob>` line gives the ids (all zeros: null); each
  `@@ -a[,b] +c[,d] @@` a hunk `[a, b, c, d]` (a count left out is 1); `Binary files … differ`: `hunks` null. A
  `state` replaces the last one (it is cumulative). It goes with each `post` that may have written (`write`, `exec`,
  `other`; with a read it changes nothing).
- **What mascc records** of a call: its reads and searches as the event names them, each read at its `versions` item,
  else at the last `state`'s blob of the file, else the base's (exact); its writes, from the `state` against the state
  before: one write per hunk that is new (the file's first change: its hunks against the base, exact; a later change:
  the hunks the earlier state didn't have, in the new version's lines exactly, and in the earlier version's lines as
  mapped through the earlier hunks; an edit inside an earlier change's lines: that change's lines), with
  `version_before` and `version_after` the blob ids and `detail.pre` `"state"`; a deleted file one write
  (`detail.deleted`), a file without hunks one whole-file write. A `post` of a `write` with no `state` writes the files
  it names with no lines (`detail.ranges` `"whole"`, `detail.pre` `"none"`). Nothing is read before a call (no
  pre-state) and nothing is published: the last `state` is the work's content (mascc-stig-git `hoststate`, kept in the
  attachment's private directory).
- **Precision.** Line ranges and blob ids are exact, so whatever mascc judges by lines and versions is as on a
  directory: `ww` between the same lines, read-before-it-changed, a landing over the work's lines (`prepare --task`),
  and the same warning ids. What needs the text is not there: no code is quoted from it; a definition in it is judged
  by lines, never by symbol (the landing check reads such a file at its base, so it never says a definition was
  removed); `mascc diff` names its changed lines (`<path>: they changed lines 2, 7; its text is in their host's sandbox,
  so mascc knows only the lines and blob ids`; `--json`: `precision` `"lines"`, `changedLines`, no `diff`). When the
  host's blobs are in the repository's objects (it pushed them), the text is read from there.
- **Another host** ([distributed.md](distributed.md)): the events go into this host's log with `state` in their
  payload; a host that applies them keeps the same state for the work, so its analyses see the same lines and ids.

Bad `state` or `versions` (a path that is absolute or has `..`, an id that is not one, a hunk that is not four whole
numbers, a repeated path, `state` on a `pre`, `versions` on anything but a `read` or of another length than `paths`) is
bad input: exit 2. *Test:* conformance `no_dir.rs` (the sandbox unreadable while mascc runs).

Not supported: subagents (a host sends a subagent's events as a session of its own), `WorktreeCreate`/`WorktreeRemove`, Claude Code's `Edit` ranges from the response (a `write` is diffed). *Test:* conformance `generic_hook.rs` (parity with the same sequence as Claude Code payloads: the same calls, accesses and warnings recorded, the same text and warnings delivered), the schemas in `spec.rs`. The code: crates/stig/hooks `generic.rs`.
