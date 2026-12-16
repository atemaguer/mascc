# Configuration

The stig policy controls which changes trigger warnings, which checks block integration and when work can land automatically. For example, a report pipeline can run a check that compares a draft’s totals with the current source data. Configure the [board](board.md) separately through its server options.

stig needs Git 2.38 or newer. Repository commands, `mascc serve` and the hook check it; with an older git, commands and the server refuse with an error that names the version needed, and the hook does nothing, says so once in `errors.log` and tells the agent once ([spec/cli.md](../spec/cli.md), "Requirements"). With git 2.38 and 2.39, the sync of a workspace with uncommitted changes takes one step more (git 2.40 has the option it uses).

## Where the policy is

The policy is in `.mascc/policy.json`, committed with the repository. `mascc setup` writes this file with the default settings if the repository has no policy, and keeps it out of `git status` through the local exclude file (as the hook files: [commands.md](commands.md#setup)); to activate its landing checks, commit it on the integration branch with `git add -f .mascc/policy.json`. You can also add a local policy that is not committed, at `~/.mascc/repos/<repo>/policy.json` (`mascc policy init --local` creates it). Its settings override the committed policy.

Use `mascc policy show --target main --json` to inspect the effective landing policy for main. Plain `policy show` describes the current checkout. The resolved JSON is [output](../spec/schemas/policy-effective.json), not an input policy. See [a failing check](operations.md#verify-a-first-landing).

For a landing, mascc reads the committed policy from the integration branch, then applies the local policy overrides. The landing output names the policy source; an older agent branch cannot bring back a policy removed from the integration branch.

- `mascc policy init` writes an example policy.
- `mascc policy show` prints the policy that is in effect: the isolation preset, the level of each rule and where it came from (the preset, or `rules`), and the settings of the landing check.
- `mascc policy test <path>` shows which path rule applies to a path.
- `mascc policy validate` prints `ok`, or the first error (exit code 1).
- `mascc policy reload` reads the policy now and says what changed since mascc last looked, and when it applies (below).

### Changing the policy while mascc runs

You don't restart anything: every hook event, SDK call and landing reads the policy files when it runs, and `mascc serve` looks at them at each tick (it compares their modification time, size and inode, and reads them when one moved). A change is told once: a `policy` event on the event stream ([events.md](events.md)), and the answer of `mascc policy reload` or the SDKs' `reloadPolicy()`.

Work in progress keeps going. What changes for it at once: the delivery of warnings (`signals.delivery`, `signals.tier`, `signals.sync_digest`: from the agent's next step, and a warning the isolation profile kept silent comes then), who sees what on the event stream (`signals.events`, `signals.observers`: from the next event), `warn.*`, `automation.*` (the next boundary or turn end), `landing.*` (the next landing), path rules and leases. What applies only to new work: the isolation level (`isolation`): work already open lands at the level it began under, work begun after the change at the new one; and where new workspaces go (`workspaces.root`, `workspaces.branch_prefix`). So a project can switch between `"profile": "isolation"` and `"awareness"` with two works open, and each keeps its workspace, its branch and its transaction.

## Example policy

All keys are optional. This example shows every key with its default value, plus one example path rule and example commands:

```json
{
  "version": 1,
  "target": "main",
  "isolation": "serializable",
  "rules": {
    "ww": "error",
    "stale_read": "error",
    "dirty_read": ["error", { "contention": "stall" }],
    "write_skew": ["error", { "direction": "both" }],
    "read_version_mismatch": "error",
    "phantom": "error",
    "isolation_violation": "error",
    "opaque": "warn"
  },
  "warn": { "enabled": true, "max_per_delivery": 5, "relevance": "auto", "uncommitted": true },
  "default_action": "warn",
  "lease": { "ttl": "30m" },
  "path_rules": [
    { "paths": ["migrations/**"], "on_conflict": "deny", "lease_ttl": "1h" }
  ],
  "landing": {
    "validate": true,
    "setup": ["npm ci"],
    "checks": ["npm test"],
    "strategy": "merge",
    "timeout": "10m",
    "accumulate": true,
    "warn": true,
    "ww": "symbol",
    "stale_reads": "symbol",
    "reads": "read-set",
    "scope": "maximal",
    "contention": { "max_wait": "10m", "starvation_after": 0, "reservation_grace": "5m" }
  },
  "workspaces": { "root": null, "branch_prefix": "mascc/", "foreign_base": "reject", "shared": "warn", "allow_reads": [], "allow_writes": [] },
  "automation": { "boundaries": "assisted", "landing": "on-done", "ready_check": "validate", "green": null, "hold": "0s", "sync": "auto" }
}
```

## Profiles

`"profile"` names a preset for a workload. `"awareness"` (the default) is what this page describes: agents of one goal hear about each other's work as they go. `"isolation"` fits several users who each work alone in their own workspace and meet only when the target is brought in and when work lands (a project with a merge button, for example):

- live warnings are silent (recorded, not delivered), except two things: when the target is brought into a workspace, the agent gets one digest of what changed that concerns its work (`signals.sync_digest`), and it is told the result of a landing;
- no arrival notes (`signals.arrival: false`): an agent is not told who else is changing a directory it enters;
- the harness lands (`automation.lander: harness`): no notice tells the agent to run `mascc land` or to commit;
- a landing with conflict markers is rejected (`landing.conflict_markers`);
- when to land stays yours: `automation.landing: "manual"` (the merge button) or `"on-turn"` (after every turn).

```json
{ "version": 1, "profile": "isolation", "automation": { "landing": "on-turn" } }
```

Any key you set yourself wins over the profile. `mascc policy show` says which values came from the profile.

## Isolation and rules

Each kind of finding is a **rule**, as in ESLint. A rule has a level:
- **`"error"`:** the finding is shown to the agent, and it blocks the landing.
- **`"warn"`:** the finding is shown to the agent, but it never blocks.
- **`"off"`:** the finding is not reported at all. Where it saves work, mascc does not even compute it.

Write a rule as its level (`"phantom": "warn"`), or as `[level, { options }]` (`"dirty_read": ["error", { "contention": "reject" }]`). Every rule has the option `min_severity` (default `"high"`): at `"error"`, only findings of that severity or higher block; lower ones are shown at `"warn"`. Findings keep their `severity` (high, medium, low, info) for order and display, and have a `level` field (`"error"` or `"warn"`). Findings of severity `info` are never delivered to the agent.

**`isolation`** is a preset that sets the default level of every anomaly rule, the way an ESLint config extends a preset. It also decides what the landing checks (`landing.reads`). Entries in `rules` override the preset, one rule at a time. If you set `landing.reads` yourself, your setting wins over the preset, and `mascc policy` says so.

| `isolation` | Blocks (`"error"`) | Reported only (`"warn"`) | Reads checked at landing | What it lets through |
|---|---|---|---|---|
| `serializable` (default) | write-write conflicts (`ww`), `dirty_read`, `stale_read`, `read_version_mismatch`, `write_skew` (both directions), `phantom` | — | `read-set`: each changed line against the version it was written from, and the integration branch | Nothing. (`phantom` findings are at most medium, so with `min_severity: "high"` they never block; this is the same as before.) |
| `snapshot` | write-write conflicts, `dirty_read` | `write_skew`, `stale_read`, `read_version_mismatch`, `phantom` | `snapshot`: reads against the branch's snapshot (first committer wins on writes) | The anomalies that snapshot isolation allows: write skew, stale reads, read-version mismatches and phantoms. |
| `read-committed` | write-write conflicts, `dirty_read` | `write_skew`, `stale_read`, `read_version_mismatch`, `phantom` | `read-committed`: each read against the latest committed version | Everything except write-write conflicts and dirty reads. |

The preset does not set `isolation_violation` or `opaque`: they keep their own defaults below.

### The rules

| Rule | Default level | Options (default) | Finding |
|---|---|---|---|
| `ww` | `"error"` (preset) | `min_severity` (`"high"`) | A write-write conflict: you and another change edited the same lines. |
| `stale_read` | `"error"` (preset) | `min_severity` (`"high"`) | Code you read has changed since you read it. |
| `dirty_read` | `"error"` (preset) | `min_severity` (`"high"`); `contention`: `"stall"` (wait for the other transaction to land) or `"reject"` | Your code uses another agent's version that has not landed yet. |
| `write_skew` | `"error"` (preset) | `min_severity` (`"high"`); `direction`: `"both"`, `"incoming"` or `"outgoing"` (the directions not listed are off) | `incoming`: the integration branch changed something your new code uses. `outgoing`: your change breaks calls that are already on the integration branch. |
| `read_version_mismatch` | `"error"` (preset) | `min_severity` (`"high"`) | A changed line uses an interface in the version you read, and the integration branch has another version. |
| `phantom` | `"error"` (preset) | `min_severity` (`"high"`) | A search you ran would now find different files. |
| `isolation_violation` | `"error"` | `min_severity` (`"high"`) | `violation: "cross_workspace"`: you accessed another workspace's files. `"shared_workspace"`: two sessions work in the same workspace. |
| `opaque` | `"warn"` | `min_severity` (`"high"`) | mascc could not see what a shell command read (part of the coverage report). |

`landing.validate: false` turns validation off: nothing blocks.

`workspaces.foreign_base` is not a rule: it does not produce a finding. A workspace created from history that the integration branch lacks is rejected at landing with a reason and the command that fixes it, before any validation. It stays a workspace setting.

## Conflicts on a path

Path rules (`path_rules`) are matched in order, and the last one that matches a path wins, as in `.gitignore`. `default_action`, and `on_conflict` in a path rule, decide what happens on a conflict (see [Warnings and write locks](commands.md#warnings-and-write-locks)):
- **`record`:** only record it.
- **`warn`:** warn the agents (the default).
- **`deny`:** a write lock (lease). Only one agent at a time can write; other agents are refused, and told why. A lock lasts while its holder is active, for `lease.ttl` after its last activity by default; a path rule's `lease_ttl` sets another duration for its paths.
- **`ask`:** the same lock, but the user decides. Codex can't ask the user, so for Codex this works like `deny`.

## Leases

A piece of work (a transaction) has a lease. Each hook event and SDK call of the session that works on it renews the lease (at most once per tenth of the TTL). If the lease is not renewed for `lease.ttl` (default `"30m"`), for example because the agent's process or machine died, the lease expires: the work's write locks and its task's reservation are released, warnings about its changes that nobody has seen yet are withdrawn, and the agents that read its unlanded changes are told that it may not land. The next mascc process to run (any hook or command) does this, and records the reason `lease_expired`. The work is not aborted: it is `expired` (`mascc status --json`), it can still land (`mascc land` validates it as usual), and the agent's next tool call in that workspace (or `mascc prepare`) makes it active again. It does not get its locks back. At its next call that may write, the agent is told what other agents changed meanwhile in the files it had read or edited ("While this work was idle, reviewer changed ledger/post.py lines 40–62, which you had edited. …"), and nothing when nobody changed them. Only an agent that worked on that work before it expired is told: an agent whose first tool call happens to land in another, idle work (for example a new worker reading a file in the main checkout) is not. `mascc abort` aborts it. Work that was prepared (`mascc prepare`) does not expire: it keeps its locks until it is landed.

A work whose agent stopped without landing or dropping it (a worktree its agent left days ago) stays open, and its changes are real until someone lands or aborts it. What other agents are told about it fades with time instead. When nothing was heard of it for `warn.idle_after` (default `"2h"`: no tool call, no event of any session in its workspace) it is **idle**: warnings about its changes come at the other agent's next natural break, not as an interruption, at most `[low]`, and say "idle for 5 hours" instead of "still being worked on"; arrival notes say it "is idle". After `warn.dormant_after` (default `"24h"`) it is **dormant**: no warning or arrival note names it any more, until it does something again. `mascc status` lists such works under `Idle`, so that you can land or abort them; `mascc land` and `mascc check` still see their changes. A work held with `mascc workspace hold` is never idle. Set either key to `"off"` to keep warnings at full strength.

Reads fade the same way. An agent that read many files hours or days ago is not told about every one that changed since: a change to a file it only read is told when it read the file less than `warn.reads_fade_after` (default `"2h"`) before the change. A change to a name its own code uses is always told, whatever the age of the read, and `mascc check` still lists every stale read. When several files the agent only read changed, it gets one line with their number, the first three files and `mascc check --live` to see each one, instead of a warning per file.

The work of an attached workspace (a checkout an orchestrator manages, [host-managed-checkouts.md](host-managed-checkouts.md)) is also **aborted** when nothing was heard of it for `lease.abandon_attached_after` (default `"24h"`; `"off"`: never): its orchestrator may never say that it ended. Other work is never aborted for idleness. A work whose orchestrator says it waits on a person (`mascc workspace hold`) neither expires nor is abandoned until it resumes.

| Key | Values |
|---|---|
| `lease.ttl` | A duration (default `"30m"`). Also the default lifetime of a write lock (`deny`, `ask`). Was `lease_ttl` before 2026-11-17. |
| `lease.unreachable` | `allow` (default), `ask` or `deny`: what a `deny` or `ask` rule does in a clone of another machine when its coordinator has not answered for 3 s, so that the lock can't be checked. With `allow` the write goes ahead and the agent is told ([several-machines.md](several-machines.md) §5). |

## Warnings

| Key | Values |
|---|---|
| `warn.enabled` | `true` (default): show agents warnings about parallel work. |
| `warn.max_per_delivery` | Warnings per tool call, 1 to 20 (default 5). |
| `warn.relevance` | `auto` (default): `symbol` for Python, TypeScript and JavaScript, `names` for every other text file. `symbol`: deliver a warning only when the other agent's change can affect this agent's work (see [Warnings and write locks](commands.md#warnings-and-write-locks)); the other warnings are recorded, not delivered; other files by lines. `names`: any text file; a change concerns an agent when it changed lines the agent read or changed (or lines within 3 of them), or when a line the agent wrote refers to a name of the change, in any file. A name is a heading's anchor, a link's target, a settings key, text in backticks, a file name, a flag, or a word shaped like an identifier (`db_host`, `maxFiles`); an ordinary word of a sentence is never one. So renaming a Markdown heading warns the agent that links to it, renaming a YAML key warns the agent whose code reads it, and two paragraphs that share a word warn no one. An agent that renames a heading is also told when another agent adds a link to the old one. A parser, where there is one, drops what cannot matter. `lines`: deliver every change to lines the agent read or changed. The exact rule: spec/policy.md "Relevance". |
| `warn.uncommitted` | `true` (default): warnings end with "See their current code: `mascc diff --uncommitted …`", and `mascc diff --uncommitted` (and `txn.read(…, { isolation: 'read-uncommitted' })` in the SDK) shows other agents' uncommitted changes. A warning that shows another agent's code for a symbol counts as a read of it (see `mascc diff --uncommitted` in commands.md). `false` hides the sentence, turns the command off, and stops warnings from counting as reads. |
| `warn.commands` | Whether warnings name mascc's read commands (`mascc diff --uncommitted`, `mascc check --live`, `mascc status --warnings`) as an optional last sentence. `auto` (default): only where the agent can run them: not in an attached workspace, not with `automation.lander: harness`, and only when the hook finds `mascc` on its `PATH` (a sandbox or host that gives the agent no mascc gets none). `on`: always (a person reads them); `off`: never. A warning carries what the agent needs either way (the other side's lines, the hunks) and says what to do in plain words. `mascc land` and `prepare` are named only for an agent that lands its own work, and git commands never in an attached workspace ([spec/hooks.md](../spec/hooks.md) "Commands in agent-facing text"). |
| `warn.idle_after` | After this long with no sign of another work (default `"2h"`), warnings about its changes come at a break, at most `[low]`, and say it is idle. `"off"`: never. |
| `warn.dormant_after` | After this long (default `"24h"`), no warning names it until it is active again. `"off"`: never. |
| `warn.reads_fade_after` | A change to a file your agent only read is not told when its last look at the file came this long before the change (default `"2h"`). A change to something its own code uses is always told. `"off"`: never fade. |
| `warn.other_users` | What one user's agents see of another user's uncommitted work (several machines, one coordinator: users come from tokens). `all` (default): everything, code included. `names`: the file and the function that changed, never a line of code. `none`: nothing; only the landing check sees it. Applies to warnings, `mascc diff --uncommitted` (and the SDKs' `read`) and `check --live`. Only the coordinator's policy files count. |

## Signals

How warnings reach agents. None of this changes what blocks a landing: that is the rules' level.

```json
"signals": {
  "tier": { "stale_read": "interrupt" },
  "delivery": { "phantom": "silent" },
  "budget": 12,
  "subscriptions": [
    { "task": "docs-*", "paths": ["docs/"] },
    { "agent": "reviewer", "names": ["db_host"], "kinds": ["ww"] }
  ]
}
```

Every warning is in one of three tiers. **Interrupt**, at the agent's next prompt or tool call: another agent changed lines or a file it wrote (`ww`), a change breaks code it calls (or its change breaks another's), and the exceptions: main changed lines it changed, its work can no longer land as it is, a function or name its own code uses changed its signature or was removed, mascc's sync conflicts, a landing was rejected (for an agent that lands). **Digest**, at its next natural break (a commit, a test run that passes, the end of its turn, or `mascc status --warnings`): stale reads of what it only read, sync notices, "another agent is in this checkout" after the first time. **Record** (status, the landing check and the event stream only): reads of another workspace by themselves, notices for another role (landing notices to an agent that doesn't land), and anything moot by the time it would be delivered (the other work was aborted, or landed; the agent re-read the file). When several warnings at one delivery come from the same other work and are about the same thing, the agent gets one message for them, with what to do and where the details are (`mascc check --live`). The exact classes: spec/policy.md "Signals".

| Key | Values |
|---|---|
| `signals.tier.<class>` | Moves a class of warnings to another tier: `interrupt`, `digest` or `silent`. Classes: `ww`, `breaks`, `landed_over`, `cannot_land`, `uses`, `sync_conflict`, `landing_rejected`, `subscription`, `checkpoint`, `shared_checkout_first`, `duplicate_same_file` (interrupt by default); `stale_read`, `sync`, `shared_checkout`, `phantom`, `landing`, `duplicate`, `other` (digest); `cross_workspace`, `other_role`, `moot` (silent). |
| `signals.delivery.<kind>` | Per finding rule (`ww`, `stale_read`, …) and notice (`checkpoint`, `landing`, `refresh`, `subscription`, `duplicate`): `interrupt` (at the agent's next prompt or tool call), `digest` (held until its next natural break), `silent` (only recorded: `mascc status --warnings` and SDK listeners that ask see it). Unset (the default): the tiers decide. Set, it decides for every warning of that kind, whatever its tier. |
| `signals.sync_digest` | `true`: when the target is brought into a workspace (mascc's sync, or your harness calling the SDK's `sync()`), the agent gets one message: what changed that concerns its work and who changed it (the agent, its user, workspace and branch, the last commit), even when every other warning is silent. Default `false`. |
| `signals.arrival` | `true` (default): at its first read or search in a directory, an agent is told which other open works are changing files there and which landed changes there since its work began: who, which files, how many lines, how long ago (`- [low] ledger/: Others here: reviewer (for Alice; "Billing") is changing ledger/post.py (12 lines), 4 min ago.`). Once per work and directory, not recursive, with that read's answer (never an interruption; when the answer already has as many warnings as `warn.max_per_delivery`, at the agent's next natural break), and nothing when it is alone there. `false`: none. The `isolation` profile sets `false`. |
| `signals.events` | Who sees, on the event stream ([events.md](events.md)), what open work reads and writes and its warnings: `all` (default) or `owners` (only its owner and `signals.observers`; the `isolation` profile's default). Landed work is never private. |
| `signals.observers` | Users who see every work's attention on the event stream, as its owner does (`["alice"]`). |
| `signals.budget` | A ceiling on interruptions per session per hour (default 12; `0`: no ceiling). Past it, warnings that would interrupt wait for the agent's next natural break (the exceptions still interrupt), and one line says how many and how to see them. A backstop: replayed through the tiers, warnings recorded in real use interrupt a session less than once an hour (3 to 5 times before). |
| `signals.subscriptions` | What a task (`task`) or an agent (`agent`) wants to hear about besides its own reads and writes (`*` matches anything; unset: everyone). `paths` (globs) and `names` (words): another agent's change to those files, or with those words, reaches it as a `subscription` notice with the hunks. `kinds`: warnings of these kinds always interrupt it. |

The SDKs take the same filter (paths, names, kinds) when they open (`signals`) and in `invalidations`: the coordinator sends only what matches.

## The landing check

| Key | Values |
|---|---|
| `landing.validate` | `true` (default): validate, and block on findings of rules at `"error"`. `false`: skip validation. |
| `landing.strategy` | `merge`, or `rebase` onto the integration branch. |
| `landing.accumulate` | If `true`, checks added with `--accept` also apply to every later landing. |
| `landing.warn` | If `true` (default), a landing warns the other agents whose work it affects. |
| `landing.conflict_markers` | `true` (default): a landing is rejected when a file it changes still has git's conflict markers (`<<<<<<< `, `=======`, `>>>>>>> `, in that order), and the result names the file and the line. This catches a harness that commits in the middle of a rebase. `false`: off. `{ "exempt": ["docs/git/**"] }`: on, except for files that show markers on purpose. |
| `landing.reads` | `snapshot`: validate reads against the branch's snapshot. `read-committed`: validate each read against the latest committed version; warnings count as reads. `read-set` (default): check each changed line against the version of each interface it was written from (the read version), and against the integration branch. This is the most precise mode. Without `landing.reads`, the `isolation` preset decides. |
| `landing.scope` | `whole`: land the whole branch or nothing. `selective`: land the commits that no finding is about, and that don't depend on such a commit. `maximal` (default): land the largest set of commits that applies, is valid and passes the checks. Under both, a commit that a held later commit completes (the later one updates the callers of what it removed, or rewrites its lines) is held with it; and when the part that could land alone fails a check that the whole branch passes, nothing lands and the rejection offers the whole branch (`wholeBranch` in `mascc land --json`). |
| `landing.contention` | `max_wait`: the longest time a landing waits. `starvation_after: n`: after n rejections, reserve the task's files so that it can land (0 turns this off). Whether a dirty read waits or is rejected is an option of the rule: `rules.dirty_read: ["error", { "contention": "stall" \| "reject" }]`. |

Commits that must land together can share a `Mascc-Group: <id>` trailer in their commit message.

## Automation

These settings are described in [Boundaries and automatic landing](commands.md#boundaries-and-automatic-landing):

| Key | Values |
|---|---|
| `automation.boundaries` | `manual`, `assisted` (default) or `autonomous`. |
| `automation.landing` | `on-done` (default): land committed work when the session or subagent in its workspace ends, if the landing check passes. `manual`: only report what is ready; you run `mascc land`. `auto`: land at every boundary (each commit, for example). `on-turn`: land at the end of each agent turn (its `Stop`; not when a subagent ends), with the same rules as `on-done`: a harness's "auto merge after every turn". Automatic landings never land uncommitted work and never resolve a merge conflict. |
| `automation.lander` | Who lands when mascc doesn't land by itself. `agent` (default): the agent is told when its work is ready to land and to run `mascc land`. `harness`: your harness lands (a merge button, the end of a turn): the agent is never told to land, to commit, to prepare, or to run any other mascc command (the rest of each notice stays), a write after your harness prepared the work is the event `unprepare` for the harness instead of a notice (`on('unprepared')` in the TypeScript SDK), and "ready to land" is an event for the harness instead (`ready_to_land` in `Watch`; `on('ready')` in the TypeScript SDK, `on_event` in Python). Either way it is said once while the work stays ready, not after every commit. `harness` does not stop mascc's own landing: with `landing` `on-turn`, `on-done` or `auto` (for the repository or an owner) mascc still lands committed work by itself, and a harness that calls `commit()` too is told the work landed already (`alreadyLanded`), or waits for mascc's landing in progress; a harness that commits and lands the agent's work itself sets `landing: manual` for it (spec/sdk.md "Landing work twice"). |
| `automation.owners` | Settings for one owner's work, which replace the ones above for it, key by key, as `workspaces.kinds` does for a kind. The owner is the person your harness names for a session (`begin({ owner })` in the SDKs, `MASCC_OWNER` for hooks); a workspace's work is its first owner's. For example, the project owner's work lands at the end of every turn and everyone else's when the harness lands it: `"automation": { "landing": "manual", "owners": { "alice u1": { "landing": "on-turn" } } }`. Any key but `owners` can be set per owner, such as `lander` or `sync`. |
| `automation.ready_check` | What the background check runs before a landing (with `manual`, and with `on-done` before the session ends). `validate` (default): validation and the merge, without the checks. `full`: the whole landing check. |
| `automation.green` | Regular expressions for the commands that count as "the tests passed", matched from the first word of each command on the line. `null` (default): usual test runners, plus `landing.checks`. |
| `automation.hold` | With `auto`: how long to wait after a boundary before landing. |
| `automation.sync` | What happens when work that concerns an agent lands on the integration branch. `auto` (default): mascc merges the integration branch into the agent's workspace itself, after the agent's next tool call, if the merge is clean and nothing else is in progress there, and the warning says what the agent must adapt. **This changes the workspace** (the agent's uncommitted changes are kept). If the merge would conflict, mascc changes nothing and the warning tells the agent to merge, with the files. If it has to wait (a tool call or a git operation is in progress), the warning says at once what changed, with the code, and that mascc will merge at the next step. For a Claude Code session, mascc merges when a batch of its tool calls has ended (PostToolBatch). Never in the main checkout, in a workspace on the integration branch, or in a checkout that two sessions share (sessions of one owner, as your harness names it, count as one once the other is quiet: no event for 2 seconds and no tool call in flight). `advise`: the warning tells the agent to merge (`git merge --autostash main`). `off`: the warning only says what landed. See [When the change lands](commands.md#when-the-change-lands-mascc-brings-it-into-your-workspace). |

## Workspaces

These settings are described in [Workspaces and sessions](commands.md#workspaces-and-sessions):

| Key | Values |
|---|---|
| `workspaces.shared` | What happens when a session starts in a checkout where another session is working. `warn` (default): both work there (shared mode). mascc tells the new agent once, in one sentence, and warns both agents when they change the same files. `steer`: mascc creates a workspace for the new session and tells the agent to do its work there. A hook cannot move a session, so `steer` relies on the agent following the instruction; it works best with Claude Code, whose file tools take absolute paths. |
| `workspaces.root` | The directory for new git worktrees (`mascc worktree new`). `null` (default): `<repo>.worktrees/`, next to the repository. |
| `workspaces.branch_prefix` | The prefix of the branch of a new workspace (default `mascc/`). |
| `workspaces.foreign_base` | `reject` (default): a workspace that started from commits the integration branch doesn't have is rejected at landing, with the command that fixes it. `allow`: land it anyway, with those commits. |
| `workspaces.allow_reads` | Files outside the agent's workspace that it may read without an `isolation_violation` finding, for example a design document or a task brief in the main checkout that the agent's instructions tell it to read. An array of globs (default `[]`: every read outside the workspace is a finding). A glob is matched against the path relative to the main checkout, for files in the main checkout, and against the absolute path, for files anywhere. A glob without a `/` matches the file name in any directory, of any checkout; start it with `/` to mean the top of the main checkout only (`"/PLAN.md"`). Only reads and searches are allowed: a write outside the workspace is still a finding (see `allow_writes`). Example: `"workspaces": { "allow_reads": ["/PLAN.md", ".briefs/**"] }`. |
| `workspaces.allow_writes` | Files outside the agent's workspace that it may write (and read) without an `isolation_violation` finding, for example the notes a worker is told to keep in the main checkout's `notes/<task>.md`. Globs, matched as `allow_reads`. Without a glob for it, a write to a file the main checkout's git ignores (`.gitignore`, `.git/info/exclude`) is reported at severity low, a warning that never blocks a landing; other writes outside the workspace are high and block. Example: `"workspaces": { "allow_writes": ["/notes/**"] }`. |
| `workspaces.publish_interval` | For clones (`mascc workspace new --kind clone`): how often a clone sends its uncommitted state to the shared remote, at most. Other agents learn about a clone's work only from what it sends, so this is how old their news about it can be. Default `"1s"`; `"500ms"` and `"2s"` work too. A background process per clone does the sending, so the agent's hook never waits for it. `"0"` sends it at every write, from the hook itself, which then waits for each push (for tests). A few seconds cost nothing measurable for tasks of minutes. |
| `workspaces.trace_ignore` | Only where file-access tracing is on ([tracing.md](tracing.md)): files whose traced reads and writes mascc does not record, as globs relative to the workspace. The default leaves out what tools make for themselves: `__pycache__` and `*.pyc`, the caches of pytest, mypy and ruff, `.tox`, `.venv` and `venv`, `node_modules`, `.cache`, and `target/` at the top. Files outside the workspace, in `.git`, ignored by git, and what `git` itself does are never recorded. An array replaces the default, so to add a glob, repeat the defaults. |
| `workspaces.kinds` | Settings for the workspaces of one kind, which replace the ones above for those workspaces, key by key. The kind is the key: `"workspaces": { "shared": "warn", "kinds": { "git-worktree": { "shared": "steer" } } }`. The kinds are `git-worktree` (a git worktree of your checkout) and `clone` (a separate clone of a shared remote): for example `"kinds": { "clone": { "publish_interval": "2s" } }`. |

## Environment variables

| Variable | Effect |
|---|---|
| `MASCC_AGENT` | A readable name for the agent in the views. |
| `MASCC_OWNER` | The person a session works for, set by a harness that runs several chats per user in one workspace (one workspace per user). Chats of one owner share the workspace's work and are not "another agent" to each other; other users' warnings name the owner. The SDK's `begin({ owner })` does the same. |
| `MASCC_TASK` | The orchestrator's task id. All retries of a task share it, so the task keeps its priority when it is redone. |
| `MASCC_DEBUG_CAPTURE=1` | Store complete hook data (as `mascc debug capture on`). |
| `MASCC_HOME` | Where mascc keeps its state (default `~/.mascc`). |
| `MASCC_MACHINE` | Names the machine or sandbox an agent runs on (default `local`). Leave it unset on one machine. Two agents with the same workspace path but different machine ids have separate work. |
| `MASCC_SYNC=off\|advise\|auto` | Overrides `automation.sync` for the agent started with it. |
| `MASCC_HOOK_SPENT_MS=<ms>` | How long a hook may already have run and still start the sync (default 4000). Past it, the agent is told mascc couldn't merge, and why. |
| `MASCC_SYNC_BUDGET_MS=<ms>` | How long the sync may take in a hook (default 3000). |
| `MASCC_DAEMON=off` | Record boundaries, but never start the background check or landing (`mascc daemon`; for benchmarks). |
