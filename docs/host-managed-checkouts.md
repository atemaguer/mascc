# Checkouts another program manages

Some orchestrators run each agent in a checkout of their own: a private, throwaway directory rebuilt at every attempt,
with its own `.git` (no remote, its own commits), whose files the orchestrator delivers itself when the work is done.
mascc can follow such work without touching the directory: the directory is **attached** to a task of the repository
where `mascc setup` ran, and everything mascc learns goes into that repository's store. Reference:
[spec/store.md](../spec/store.md) §7.4, [spec/cli.md](../spec/cli.md), [spec/hooks.md](../spec/hooks.md) §7.

## What the orchestrator does

1. **Attach each attempt's directory** to the task (one task per piece of work, the same key for every attempt):

   ```sh
   mascc workspace attach /checkouts/7f3a --repo ~/src/app --start 9b21e07 --target main --base 4dcf860 \
     --task tag-7/work/42 --agent reviewer \
     --title "Move billing to the new ledger" --for Alice --json
   ```

   It prints the workspace id (`ws-…`), the same for every attempt of the task. Everything in the directory that
   differs from its base is the work's own. `--start` is the commit the directory's content starts from: the base is
   its merge base with the target's tip, so after a merge of the target into the work the target's lines are not
   counted, and a task that goes on after its work landed doesn't count the landed lines again. `--base` is the base
   when `--start` gives none (the repository lacks it, or the target branch doesn't exist yet). `--json` says which
   (`base_from`). `--agent`, `--title`, `--for` and `--target` are kept for the task's later attaches. Other agents' warnings name the work by its agent, `--title` and
   `--for` (`reviewer (for Alice; "Move billing to the new ledger")`), never by its directory. mascc writes nothing in the directory: it reads it through a git
   directory of its own, in its state directory, so the orchestrator's `.git` and files are never changed. The next
   attempt, in a new directory (maybe from a new base, such as a merge of the target), is attached the same way and
   continues the task's open work there; the old directory may be gone. Each attempt may be a new harness session:
   the re-attach ends the earlier sessions, and what was queued for them and not delivered goes to the next session
   at its first event (a host that keeps one session id across attempts loses nothing either).

   The work's unit is yours, not a harness session's: `--max-per-delivery <n>` (1 to 20) sets how many warnings one
   delivery shows it (a three-call follow-up may want 1), and `--interruptions-per-hour <n>` (0: none) its ceiling on
   interruptions, counted across all its sessions (one per turn, say). Both replace the policy's
   (`warn.max_per_delivery`, `signals.budget`) for this work only, are kept for later attaches, and `policy` drops
   them.

2. **Pass each hook event of the agent to mascc**, with the repository and the workspace in the environment:

   ```sh
   MASCC_REPO=~/src/app MASCC_WORKSPACE=ws-… MASCC_AGENT=reviewer MASCC_TASK=tag-7/work/42 MASCC_STRICT=1 \
     mascc hook --agent claude-code < payload.json
   ```

   A harness whose events are not Claude Code's or Codex's: send them in mascc's own small form with
   `mascc hook --agent generic` ([generic-hook.md](generic-hook.md)), with the same environment.

   The event is recorded in that workspace whatever the payload's `cwd` (the attached directory or below it); paths
   are taken relative to the attached directory. Its answer (`additionalContext`) carries the warnings about other
   agents' work. Other agents (in git worktrees, clones, or other attached directories) are warned about this one's
   uncommitted changes as about anyone's: mascc reads the attached directory's files against its base. The warnings
   the agent gets name no command (no `mascc …`, which it may not have, and no `git merge` or `git fetch`: merging and
   landing are the orchestrator's): the other side's lines are inline, and what to do is said in plain words ("your
   landing will be checked against it: update your calls to fit it"). Since your orchestrator may relay what the agent
   says to people, its warnings carry no codes either: no `[high]` or `[ww]` (they are in the data below), lines as
   `line 4`, and no `for <requester>` when the other work is for the same requester. Another attached work of the same
   `--agent` (or `MASCC_AGENT`) is named `your own other work, "<title>"`, or `another session of yours` without a
   `--title` or with the reader's own title (two sessions you titled alike); never by its task key. Nor do its
   warnings say "snapshot": "You don't have their change in your checkout yet". `mascc findings` gives the same text
   the hook gives the agent. Files the agent reads outside the directory are not recorded. `MASCC_STRICT=1` makes a repository or workspace that isn't
   there an error (exit 1, one line on stderr) instead of an event recorded nowhere. Start the hook with the same
   `HOME` (or `MASCC_HOME`) that `mascc setup` ran with: mascc finds the repository's state there, and without `HOME`
   it looks in `/.mascc`. When it finds none, the line says where it looked and why (`... is not a repository where
   mascc is set up: no mascc state directory (HOME is not set; looked in /.mascc)`). The hook starts no background
   process for such a workspace and needs no `mascc serve`. It publishes the directory's state (for when the directory
   is gone) once per batch of tool calls, at `PostToolBatch` when the harness sends it, and never for a batch of
   reads. What it keeps is in mascc's state directory, never a ref of your repository: nothing of it shows in
   `git log --all`, `git for-each-ref` or a `push --mirror`. Its objects are kept from `git gc` by a kept pack
   (`objects/pack/pack-*.keep`) until the work ends.

   **Warnings as data.** If your orchestrator reads the hook's answer itself (it passes `hookSpecificOutput` on to
   the harness and drops keys it doesn't know), add `MASCC_ANSWER=full` to the hook's environment. The answer then
   also has `"mascc": {"warnings": [...]}`, always (an empty list when there is nothing), one object per warning the
   answer delivered: a stable `id`, a `severity` for you to branch on (`conflict`: the two works changed the same
   lines, or what this one read went stale because the other landed, or the target changed this work's lines; one
   clash gives each side one `conflict`, so two works that change the same lines have their `ww` and no second
   conflict for a read of the other's unlanded change; `awareness`: everything else, adjust without a message), the finding `kind` and a plain-words `label`
   (`read before it changed`), the `path` and `lines`, the other work (`task` exactly as you gave it, `agent`,
   `title`, `for`, `state`) and the warning's `text`. The task key is data only: the agent's text never names it.
   Schema: [spec/schemas/warning.json](../spec/schemas/warning.json); the severity table is in
   [spec/hooks.md](../spec/hooks.md) "The answer for a host". `mascc prepare --json` gives its findings as the same
   objects (`warnings`), with the same ids. Without the switch, the answer is exactly what Claude Code and Codex
   accept.

   **Arrival notes.** At an agent's first read or search in a directory, it is told who else is changing files there
   (`ledger/: Others here: reviewer (for Alice; "Billing") is changing ledger/post.py (12 lines), 4 min ago`), by
   their agents and labels as you gave them at attach. In the data it is kind `arrival`, `severity` `awareness`,
   `delivery` `digest`, with `arrival.paths` and `arrival.others` (each other work's `task`, `agent`, `title`, `for`,
   `state`, its files there and when): nothing to wake a session for. `signals.arrival: false` turns it off.

   **Who works where.** `mascc status --task tag-7/work/42 --json` gives one work's state (`open`, `prepared`,
   `landed`, `abandoned`), agent and labels, the files it read and wrote, its last activity, when it was last
   attached and how many warnings wait for it; `mascc status --all --json` every open work of the repository the same
   way, including tasks attached with nothing recorded yet, so you can see that an attached work is being recorded.
   Both take `--repo`. The workspace id is derived from the machine and the task key: it is unique within one
   repository only, so key it with the repository. Attaching a directory that is attached to another task closes that
   task's attachment and says so (`"replaced": {"task": …}` in `--json`, a line on stderr).

   **Warnings between turns.** A hook's answer reaches an agent only during its turn. To learn that another work
   landed over what an idle session read or changed, poll the findings feed, for example once a minute per
   repository:

   ```sh
   mascc findings --all --attached --since "$cursor" --json --repo /path/to/repo
   ```

   It prints, grouped by task key, the warnings queued for each open work as the same objects as `MASCC_ANSWER=full`
   (with `delivery`: whether the agent hears it at its next prompt or tool call, `interrupt`, or at its next break,
   `digest`),
   the ids of warnings that left the queue since (`gone`: `delivered` by a hook, or `withdrawn`), and a new `cursor`
   to pass next time (opaque; keep one per repository). Nothing new: `"works": []`, exit 0. `--task <key>` reads one
   work. When another work lands over lines a work changed, that work's feed has the conflict at once
   (`severity: "conflict"`), before its agent's next turn. Reading the feed marks nothing delivered: wake the session
   (for example only for `conflict`) without repeating the warning's text in your prompt (say why in your own words).
   Pass your prompt through the work's `UserPromptSubmit` hook (Claude Code and Codex both run it): its answer
   (`additionalContext`) tells the agent the `interrupt` warnings, with the same ids (in `mascc.warnings` under
   `MASCC_ANSWER=full`), so the agent has them even if it answers without a tool call, and the next read of the feed
   lists them in `gone` as `delivered`. `digest` warnings still wait for the agent's tool calls after a break. The
   rules are in [spec/hooks.md](../spec/hooks.md) "The feed and the hook".

3. **Check before landing**, from any directory of the repository (a temporary `git worktree add --detach` is fine):

   ```sh
   mascc prepare --task tag-7/work/42 --target main && run-the-tests
   ```

   Exit 0: nothing blocks: the verdict, then the findings that don't block (`(1 finding, none blocking)`, one line
   each, as below); 1: blocking findings, with a short text on stdout (one line per finding, most severe first:
   which reads went stale, which lines conflict; then the verdict), fit to show to the agent that repairs the work; 2:
   wrong usage or setup. Either text stays under 6 KiB. The directory is not needed: the work is validated from what
   mascc recorded and from its last published state.

4. **Say how the work ended.** After landing it (with its own merge commit, or the work's commit):

   ```sh
   mascc land --record <commit> --task tag-7/work/42
   ```

   Or, when the work ended without landing: `mascc abort --task tag-7/work/42`. A record is best effort (a record for
   work that already expired is harmless). Both close the attachment. mascc never
   lands an attached workspace's work itself (`mascc land` refuses it), and never syncs its directory: the orchestrator
   manages its files. Commits that reach the target some other way (the orchestrator fast-forwards it from a remote)
   are landings by others, as always.

## Checkouts in a sandbox

When the agent's checkout is in a sandbox this machine can't read, attach the task with `--no-dir` instead of a
directory (`mascc workspace attach --no-dir --repo … --task … --start …`), send the agent's events from your host-side
adapter with paths relative to the checkout, and report the work's files with each writing event (`state`: each changed
file's blob ids and hunks against the base, from one `git diff` in the sandbox). Everything above holds, but mascc
knows the work's changed lines and blob ids, not its text. How: [generic-hook.md](generic-hook.md) "Agents in a
sandbox".

## What the operator sees

In the repository, `mascc status` names each attached work by its agent and labels, as warnings do, never by its
directory (new at each attempt), workspace id or branch, and says that its host lands it:

```text
Working now
  for Alice; "Move billing to the new ledger"  reviewer (Claude Code, 2m ago)

Waiting to land
  reviewer (for Alice; "Move billing to the new ledger") → main  3 files changed; landed by its host

Hooks  passed by the host for 1 attached workspace
```

Its uncommitted files are its normal state, not a reason it waits. The host passes the hooks, so status doesn't ask
for `mascc setup` because of attached work; it still does when agents work in the repository's own workspaces without
hooks. After `land --record` the work is listed under "Landed in the last day", `by its host`. `mascc check`, `land`
and `log` name it the same way; `--json` keeps the directory (`workspace_root`).

## Work nobody closes

An orchestrator may not see every ending (a session closed elsewhere). The lease (30 minutes) already releases what an
idle work holds; on top of that, an attached work that nothing was heard of for `lease.abandon_attached_after`
(default 24 hours: no hook event, no attach, no prepare) is aborted by mascc and its attachment closed. Set it in the
policy, longer, or `"off"`:

```json
{ "version": 1, "lease": { "abandon_attached_after": "3d" } }
```

## Work that waits on a person

A session often waits hours for a person's answer or approval, with its work uncommitted. Past the lease (30
minutes), mascc would release its locks and its task's reservation, and other agents would be told its work may not
land, and build over it. The host knows when a session starts waiting and when it goes on: it says so.

```sh
mascc workspace hold --task "$TASK" --repo "$REPO" --reason "waiting on Alice"   # [--until 8h]
mascc workspace resume --task "$TASK" --repo "$REPO"
```

While it is held, the work's lease does not expire (it keeps its write locks and its task's reservation), it is not
abandoned for idleness, and other agents' warnings and `mascc status` say it is paused and why:

```
  Their work: uncommitted; Builder ("Add a glossary") is paused: waiting on Alice.
```

It works for any work with a task key (`MASCC_TASK`), attached or not. The host need not call `resume`: the next hook
event of the work's sessions that shows its agent working (its next prompt, a tool call) resumes it; the end of a turn
(`Stop`) does not, so holding at the moment the agent asks its question is safe in either order. `--until <duration>`
bounds the hold: after it, the normal rules apply (an idle work's lease runs out, and an attached work is abandoned
`lease.abandon_attached_after` later). `mascc status --task <key> --json` has `paused` (`reason`, `since`, `until`),
and a warning's `other.paused` (`MASCC_ANSWER=full`) says the same of the other work.

## Hosts on several machines

An orchestrator that runs on several machines keeps one store per machine and lets them exchange their logs through
the git remote they share ([spec/distributed.md](../spec/distributed.md) §5):

```bash
export MASCC_MACHINE=deploy1.4f2a9c0d1e3b5a7c   # unique per machine and repository
export MASCC_STORE=/var/lib/orchestrator/mascc/acme-app   # one store for every bare repository of this remote
export MASCC_REMOTE_ID=github.com/acme/app      # the remote's identity, if a repository has no remote configured
                                                 # (`mascc sync remote-id <url>` prints what mascc would derive)
# No `mascc setup` needed: the first attach, hook or sync makes the store (setup still works, and does the same).
mascc workspace attach /work/attempt-3 --repo /repos/acme-app-base-1.git --task tag-7c1e/work/5b0f --start main
# At each turn end, and on a slow timer (30–60 s) if your credential is minted per operation:
mascc sync --once --repo /repos/acme-app-base-1.git --command /opt/orchestrator/mascc-git
```

With `MASCC_STORE`, mascc writes nothing into the repositories (no config, hooks, refs or objects) nor into `$HOME`:
everything goes into the store, which has its own object database. The store is made at its first use, so **set
`MASCC_MACHINE` (and `MASCC_STORE`) on every call that may make it, hooks included**: a store made without
`MASCC_MACHINE` is host `local`'s, and a later sync with `MASCC_MACHINE` set fails and says so (`mascc sync rehost --to
<id>` fixes it). `--command` (or `sync.transport: command`) runs your program once per fetch and once per push as
`<program> fetch|push <objects dir> <refspec>…`, so the credential stays yours. If you move the refs yourself, pass
`--refs-in` (a bundle of the remote's `refs/mascc/hosts/*` and `refs/mascc/wip/*`, or simply a git directory, such as
your bare repository, into which you fetched them) and `--refs-out <dir>` (mascc writes `push.bundle` and
`refs.json`), push, then run `mascc sync --once --ack <dir>`. The bundle never carries what the remote's branches
have: those of a git directory given as `--refs-in`, or the commits you name with `--have <commit>` (your base, say),
so a work on a new base sends only its own objects. Exit 75 means another sync of the store is running: skip this one.
Hooks never sync on their own while `sync.transport` is `off` (the default): your program decides when.

**Landing on the remote yourself.** If you land a work from a checkout of your own, so that the commit never reaches
the repository mascc reads, record it with `mascc land --record <full commit id> --task <key> --target <branch>`: the
work is closed at once, and what the landing means for the other works is worked out by the first `mascc sync` after
the commit arrives (a fetch into the repository, or a `--refs-in` that carries the branch), on this host and on the
others. You need not move any ref of the repository mascc reads: a `--refs-in` git directory with the remote's
branches is enough, and mascc reads the landed commit and the remote's branch from its store, never writing them into
the repository. If the store has the commit already when you record it, the landing is worked out at once.

**A machine that lost its store.** A new store under the same `MASCC_MACHINE` finds its host's log on the remote
written by the old one, and its sync is refused. If the old store is gone for good, `mascc sync adopt --force` (with
your usual transport options) continues that log: the old store's unpushed events are lost, and its open works are
ended for every host. `mascc findings --all --hosts` lists, besides your own queue, the warnings other machines
delivered to their sessions.

**Keeping file content on your machines.** If your operators allow no file contents on the git server, set
`MASCC_SYNC_CONTENT=metadata` (or pass `--content metadata` to `workspace attach` and `sync`). Then no file content
leaves the host: no work-in-progress commits, and the log carries paths, line ranges, blob ids and the symbol lists
mascc computes on your machine, never text, command output, prompts or search patterns. You decide, per work: the
attach records it, and nothing loosens it (a repository's `sync.content` can only tighten it, to `metadata`). Other
hosts then warn about such work by its lines and by the reported symbols, say so in each finding's `precision`
(`lines`, `names`), and never land it: its host does ([spec/distributed.md](../spec/distributed.md) §7).

**Nothing machine-local, whichever you choose.** Anyone who can fetch `refs/mascc/*` reads the log, so under `full`
and `metadata` alike it names files relative to the work's directory and never where things are on your machine: no
absolute path (a file outside the work's directory is left out), no transcript path, no workspace directory, no
process id, and your home directory, the store and your repositories' directories are replaced where a command or
its output names them (`~`, `<store>`, `<repo>`). A workspace's user is published only when a token or gateway names
it, never your login. What an agent itself typed or a tool printed (a login name in a command's output) is content:
`full` publishes it as it is ([spec/distributed.md](../spec/distributed.md) §7 "Machine-local identifiers").
