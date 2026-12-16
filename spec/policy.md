# Policy

The stig policy controls how agents handle conflicting changes, what blocks a landing and what stig automates. Configure the [board](board.md) separately. It is JSON. The exact shape is [`schemas/policy.json`](schemas/policy.json) (JSON Schema, with every default); this file says where the policy is read from, how layers combine, and how errors are reported.

## Files and layers

A policy is built from layers. Each layer is one JSON object of the same shape. The built-in defaults are the bottom layer; each later layer overrides it.

| Order | Layer | Where |
|---|---|---|
| 0 | built-in defaults | the `default` values in `schemas/policy.json` |
| 1 | committed policy | `<workspace root>/.mascc/policy.json` (see "Which committed file" below) |
| 2 | local policy | `policy.json` in the repository's state directory: `$MASCC_HOME/repos/<key>/policy.json` (`MASCC_HOME` defaults to `~/.mascc`; `<key>` is in [store.md](store.md)). Not committed; shared by every workspace of the clone. |
| 3 | SDK policy | `open({ policy })` in the SDK only: an object of the same shape, `version` optional. `open({ policyFiles: false })` skips layers 1 and 2. |

A missing file is not an error: the layer is skipped. A file that exists but cannot be read is an error.

**Which committed file.**
- Whatever validates work reads `.mascc/policy.json` from the **tip of the integration branch** (`git show <target>:.mascc/policy.json`), not from the workspace: `mascc land`, `mascc check`, `mascc prepare` (and in the SDK `txn.commit()`, `txn.validate()`, `txn.prepare()`, and background landings). A work branch cannot change the policy that judges it, and `check` judges with the policy `land` will use. If the target branch does not exist, that is a policy error.
- Every other reader (the hook, `policy`, `workspace`, `test-status`) reads the file **on disk in the workspace** where the work happens (for the hook: the workspace of the payload's `cwd`). `check --warn` routes each warning by its recipient's workspace policy (`automation.sync`).

**How a layer overrides the one below.**
- Scalars (`target`, `isolation`, `default_action`, `lease.ttl`): the upper layer's value replaces the lower one.
- Objects `warn`, `landing`, `workspaces`, `automation`, and `landing.contention`: merged key by key. A key the upper layer does not set keeps the lower value.
- `path_rules`: the upper layer's rules are **appended** after the lower layer's. Because the last matching rule wins, the local policy's rules win.
- `signals.delivery`: merged kind by kind. `signals.tier`: merged class by class. `signals.subscriptions`: appended, as `path_rules`. `signals.budget`: replaced.
- `rules`: merged rule by rule. An entry replaces the whole lower entry for that rule (level and options). Options not given take the rule's option defaults, not the lower layer's options.
- `isolation` and `rules` are resolved after all layers: each rule's level is the preset's (from the final `isolation`), unless some layer has an entry for it.
- `landing.reads`: if any layer sets it, that value is used whatever the preset is. If no layer sets it, it follows the final `isolation` (table below).

The result is the **effective policy**. `mascc policy show` prints it as text; `mascc policy show --json` prints it as JSON. That JSON is the internal resolved form, **not a policy file**: it has `lease.ttl_ms`, `landing.timeout_ms`, `rules.<id>` as `{ level, options, source }`, `rule_overrides`, `landing.reads_source` and `source` (the layer files, joined with ` + `). It does not validate against `policy.json`. See [gaps.md](gaps.md).

## Keys

All keys except `version` are optional. Unknown keys are errors in every object, except `$comment` (a string or an array of strings), which is allowed in every object and ignored.

| Key | Type | Default | Meaning |
|---|---|---|---|
| `version` | `1` | (required) | Format version. |
| `target` | branch name | unset: the one `mascc setup` recorded, else the repository's default branch ("The integration branch" below) | The integration branch. |
| `profile` | `awareness` \| `isolation` | `awareness` | A named preset of policy keys for a workload ("Profiles" below). |
| `isolation` | `serializable` \| `snapshot` \| `read-committed` | `serializable` | Preset for the anomaly rules and `landing.reads`. |
| `rules.<rule>` | level, or `[level]`, or `[level, options]` | from `isolation` | Overrides one finding rule (below). |
| `warn.enabled` | boolean | `true` | Deliver warnings to agents. |
| `warn.max_per_delivery` | integer 1–20 | `5` | Warnings per tool call. An attached work's attach may set its own (`--max-per-delivery`, [cli.md](cli.md#mascc-workspace)). |
| `warn.relevance` | `auto` \| `symbol` \| `names` \| `lines` | `auto` | How a live warning finds the agents a change concerns ("Relevance" below). `auto`: `symbol` for a file a parser reads (Python, TypeScript, JavaScript), `names` for every other text file. |
| `warn.idle_after` | duration \| `off` | `2h` | Another open work that nothing was heard of for this long (no call, no event of a session in its workspace, no begin, attach, prepare, hold or resume) is **idle** ([store.md](store.md) §5.4): warnings about its change are in the tier class `idle` (digest), at most `low`, and say how long it has been idle; arrival notes say it is idle. A held work is never idle. `off`: never. |
| `warn.dormant_after` | duration \| `off` | `24h` | Another open work that nothing was heard of for this long is **dormant** ([store.md](store.md) §5.4): no warning or arrival note names it (its queued warnings are moot: `moot: dormant`) until it is active again. The landing check still sees it; `mascc status` lists it under `Idle`. A held or prepared work is never dormant. `off`: never. |
| `warn.reads_fade_after` | duration \| `off` | `2h` | A stale read of what the work only read (tier class `stale_read`: not a changed signature or removed name its code uses, not one that stops its landing, nor one whose text says its change uses or refers to what changed), where the work's newest access of the file (any session of the work) came more than this long before the change was queued, is moot (`moot: faded read`, "Moot" below): never delivered. Measured when the warning is queued, not when it is delivered, so a digest that waits for a break does not fade. The landing check (`mascc check`, `land`) still reports it. `off`: reads never fade. |
| `warn.uncommitted` | boolean | `true` | Enables `mascc diff --uncommitted`; warnings name it; a warning that shows code counts as a read. |
| `warn.commands` | `auto` \| `on` \| `off` | `auto` | Whether texts for agents (hook answers, the SDKs' `invalidations()` and `format()`) name the read commands (`mascc diff --uncommitted`, `mascc check --live`, `mascc status --warnings`) as an optional last sentence. `auto`: where the agent can run them: not an attached workspace, `automation.lander` not `harness`, and (in the hook) a program `mascc` on the hook's `PATH`. `on`: always; `off`: never. Landing and git commands follow their own rules ([hooks.md](hooks.md) "Commands in agent-facing text"). |
| `warn.other_users` | `all` \| `names` \| `none` | `all` | What one user's agents see of another user's uncommitted work (users: [grpc.md](grpc.md) "Identity"). `all`: its code, as for their own other agents. `names`: the file and the function, never a line of code (warnings lose their code and say so; the uncommitted read lists the work without its text; `check --live` findings lose their code; a warning shown this way is not a peek). `none`: nothing of it (its warnings are not delivered; the uncommitted read and `check --live` leave it out). Work that landed is on the target and is never private. The coordinator enforces it where it hands content out (deliveries, `News`, `Read`, `Validate` with `live`, `mascc diff --uncommitted`, `mascc check --live`), and reads it only from the repository's policy files (the main checkout's committed policy and the local one), never from a connection's policy, so a reader can't lift it for itself. The landing check always sees every work. |
| `signals.delivery.<kind>` | `interrupt` \| `digest` \| `silent` | unset: the tiers decide | How every warning of one kind reaches agents, whatever its tier ("Signals" below). `<kind>`: a finding rule (`ww`, `stale_read`, …) or a notice (`checkpoint`, `landing`, `refresh`, `subscription`, `branch`, `duplicate`). Separate from the rule's level: it never changes what blocks a landing. |
| `signals.tier.<class>` | `interrupt` \| `digest` \| `silent` | the class's tier ("Signals" below) | Moves one tier class to another tier. |
| `signals.budget` | whole number ≥ 0 | `12` | A ceiling on interruptions per session per hour; past it, what would interrupt waits for the next natural break (the exceptions still interrupt) and one line says so. `0`: no ceiling. An attached work's attach may set its own, counted for the work across its sessions (`--interruptions-per-hour`, [cli.md](cli.md#mascc-workspace)). |
| `signals.sync_digest` | boolean | `false` | When the target is brought into a workspace, by mascc's own sync or by the harness calling the SDK's `sync()`, the agent gets **one** digest of what changed that concerns its work: the sync's notice (kind `refresh`: what it brings, what of the agent's code still uses the old version, what to read again), followed by the envelope of each landed work it brings, at most three, those that change files the agent touched first: `  <agent> (user <user>, workspace <w>, branch <b>): task "<task>", last commit "<subject>"; landed, changing <files>` (the user only when it is another one). It is delivered at the agent's next step whatever `signals.delivery` says (also when `refresh` is `silent`) and also with `warn.enabled: false`, when it is the only thing delivered. Without it, the SDK's `sync()` only returns the text to its caller, as before, and the notice has no envelope. |
| `signals.arrival` | boolean | `true` | At a work's first read or search in a directory (not recursive), one note, kind `arrival`, says which other open works changed files there and which landed changes there since the work began: who, which files, how many lines, how long ago ([hooks.md](hooks.md) "Arrival notes"). Observed facts only; silent when there is nothing to say. It comes with that read's answer while it fits the delivery's limits (after every warning, never in a warning's place), else at the next natural break; it never interrupts (`signals.delivery` and `signals.tier` do not name it). `false`: none. On by default for every kind of workspace (attached ones included: their agents see each other only through their host); the `isolation` profile presets `false`. |
| `signals.events` | `all` \| `owners` | `all` | Who sees, on the event stream ([grpc.md](grpc.md#events), `mascc events`), what open work reads and writes and its warnings, syncs and invalidations (`read`, `wrote`, `warned`, `synced`, `invalidated`). `all`: every subscriber. `owners`: only the work's owner (its workspace's user) and the `signals.observers`; the other subscribers get `begun`, `ended`, `ready`, `landing`, `landed`, `rejected` and `deferred` of it. Work that landed is on the target and is never private. A subscriber's user is its token's over TCP; a local harness (the Unix socket) names the user it subscribes for. Read from the repository's policy files only, as `warn.other_users` is. The `isolation` profile presets `owners`. |
| `signals.observers` | array of user names | `[]` | Users who see every work's attention on the event stream, as its owner does (an observer grant: a coordinator's dashboard, a reviewer). An upper layer's array replaces a lower one's. |
| `signals.subscriptions[]` | object | `[]` | `{ task?, agent?, paths?, names?, kinds? }`: what a task or an agent wants to hear about besides its own reads and writes ("Signals" below). At least one of `paths`, `names`, `kinds`. |
| `default_action` | `record` \| `warn` \| `deny` \| `ask` | `warn` | Conflict action for paths no path rule matches. |
| `lease.ttl` | duration | `30m` | How long a transaction keeps its write locks and task reservation without activity of its session; then its lease expires (reason `lease_expired`, [store.md](store.md) §5.2): they are released, and the transaction stays open and landable. Also the default lifetime of a `deny`/`ask` write lock after its holder's last activity. |
| `lease.unreachable` | `allow` \| `ask` \| `deny` | `allow` | What a `deny` or `ask` path rule does in a workspace on another machine when its coordinator has not answered for 3 s, so that the write lock can't be checked ([grpc.md](grpc.md) "The forwarding process"). `allow`: the write goes ahead and the agent is told that the lock was not checked (a hook never stops an agent because the network is down, and the landing check still judges the work); `ask`: the user is asked; `deny`: the write is refused until the coordinator answers. |
| `lease.abandon_attached_after` | duration \| `off` | `24h` | An open work of an attached workspace (a directory another program manages, [store.md](store.md) §7.4) that nothing was heard of for this long (no event of its sessions, no call, no attach, no prepare) is aborted by mascc (reason `idle`, as `mascc abort`: its reservation released, its undelivered warnings withdrawn, its readers warned) and its attachment closed, by the first hook event or command that opens the store after it: its host may never say that it ended. `off`: never. Only attached workspaces: other work is never aborted for idleness (its lease expiry only releases it). A work its host holds (`mascc workspace hold`, [store.md](store.md) §5.2 "Held") is not aborted while held; after a hold's `--until`, the period counts from then. No policy key caps `--until`: a hold without it has no end either, and its host owns it. |
| `path_rules[]` | object | `[]` | `{ paths, on_conflict?, lease_ttl? }`; last match wins. |
| `path_rules[].paths` | non-empty array of globs | (required) | Workspace-relative, gitignore-like globs (below). |
| `path_rules[].on_conflict` | action | `default_action` | Action for matching paths. |
| `path_rules[].lease_ttl` | duration | `lease.ttl` | How long a write lock on matching paths survives its holder's inactivity (the lock's, not the transaction's lease). |
| `landing.validate` | boolean | `true` | `false`: no validation, nothing blocks. |
| `landing.setup` | array of commands | `[]` | Shell commands run in the candidate before the checks. |
| `landing.checks` | array of commands | `[]` | Shell commands that must exit 0 in the candidate. |
| `landing.strategy` | `merge` \| `rebase` | `merge` | How the work is put on the target. |
| `landing.timeout` | duration | `10m` | Time limit for setup and checks. |
| `landing.accumulate` | boolean | `true` | Checks added with `land --accept` apply to later landings. |
| `landing.warn` | boolean | `true` | A landing warns the agents it affects. |
| `landing.conflict_markers` | boolean, or `{ check?, exempt? }` | `true` | Reject a candidate whose changed files (what the landing changes on the target, added or modified) have git's conflict markers in the shape git writes: a line `<<<<<<< …` (or `<<<<<<<`), later a line `=======`, later a line `>>>>>>> …` (a diff3 `||||||| …` line may stand between). A `=======` alone (a Markdown heading's underline), a quoted marker, or a start without its end is not a conflict; binary files are skipped. Runs on the candidate before `landing.setup` and `landing.checks`, also with `--force` and in a dry run; the result is a check run with `source: "markers"`, `command: "conflict markers"` and one `<file>:<line>: <marker line>` per conflict in its `output`, shown only when it fails (reason `conflict markers in the files it changes: …`). `false` (or `check: false`): off. `exempt`: globs (as `path_rules[].paths`) of files that show markers on purpose. Shown as `{ check, exempt }`. |
| `landing.ww` | `symbol` \| `lines` | `symbol` | How overlapping writes are matched. |
| `landing.stale_reads` | `symbol` \| `symbol-strict` \| `lines` | `symbol` | How stale reads are matched (with `reads` `snapshot` or `read-committed`). |
| `landing.reads` | `snapshot` \| `read-committed` \| `read-set` | from `isolation` | How reads are validated. Set explicitly, it wins over the preset. |
| `landing.scope` | `whole` \| `selective` \| `maximal` | `maximal` | Which commits land. |
| `landing.contention.max_wait` | duration | `10m` | Longest a streak of deferrals may last before the landing falls back. |
| `landing.contention.starvation_after` | integer ≥ 0 | `0` | Reserve a task's files after this many rejections; `0` is off. |
| `landing.contention.reservation_grace` | duration | `5m` | How long a reservation outlives its task's last transaction. |
| `workspaces.root` | path or `null` | `null` (`<repo>.worktrees/` next to the repo) | Directory for new git worktrees (`mascc worktree new`). |
| `workspaces.branch_prefix` | string | `mascc/` | Prefix for new workspace branches (`mascc worktree new`, a detached workspace put on a branch to land). No whitespace, `..`, `~^:?*[\`. |
| `workspaces.foreign_base` | `reject` \| `allow` | `reject` | A workspace based on commits the target lacks. |
| `workspaces.shared` | `warn` \| `steer` | `warn` | A second session in a busy checkout. |
| `workspaces.allow_reads` | array of globs | `[]` | Files outside the work's workspace whose reads and searches are not an `isolation_violation` (writes are, unless `allow_writes` allows them). Each glob is matched against the path relative to the main checkout (for files in the main checkout) and against the absolute path (any checkout). An upper layer's array replaces a lower one's. |
| `workspaces.allow_writes` | array of globs | `[]` | Files outside the work's workspace whose writes (and reads, and searches) are not an `isolation_violation`, matched as `allow_reads`. Without it, a write to a file that git ignores in the checkout it is in (the main checkout or another workspace; `git check-ignore`; a tracked file is never ignored) is an `isolation_violation` of severity low, a warning, never blocking (and a read or search of such a file is none, [findings.md](findings.md)); any other write outside the workspace is high. An upper layer's array replaces a lower one's. |
| `workspaces.publish_interval` | duration (`"1s"`, `"500ms"`) or `"0"` / `0` | `"1s"` | A workspace the coordinator can't read directly (kind `clone`) publishes its uncommitted state at most once per this interval ([store.md](store.md) §7.1), by its background process: a hook never waits for the push. `0`: at every write, by the hook itself (slower: each write's hook waits for a push). Shown as `publish_interval_ms`. |
| `workspaces.trace_ignore` | array of globs | `["**/__pycache__/", "*.pyc", "**/.pytest_cache/", "**/.mypy_cache/", "**/.ruff_cache/", "**/.tox/", "**/.venv/", "**/venv/", "**/node_modules/", "**/.cache/", "target/"]` | In a workspace whose kind traces its processes ([hooks.md](hooks.md) §11): files whose traced reads and writes are not recorded, matched against the path relative to the workspace. The default leaves out what tools make for themselves (bytecode, caches, virtual environments, dependencies, build output). Never recorded from a trace, whatever this says: files outside the workspace, in `.git`, ignored by git, and what `git` processes do. An upper layer's array replaces a lower one's (to add a glob, repeat the defaults). |
| `workspaces.kinds` | object | `{}` | Rules for the workspaces of one kind: `{"<kind>": {…}}`, with the keys above (not `kinds`). For a workspace of that kind they replace the general ones, key by key. A kind name has only `a-z`, `0-9` and `-` (`git-worktree`). Layers merge key by key, per kind. |
| `automation.boundaries` | `manual` \| `assisted` \| `autonomous` | `assisted` | What counts as a boundary. |
| `automation.landing` | `manual` \| `auto` \| `on-done` \| `on-turn` | `on-done` | When mascc lands committed work itself. `on-turn`: at the end of an agent's turn (its `Stop` event, or its session's end; not a subagent's end), with the same deferral rules as `on-done` (only committed work, nothing uncommitted in the workspace, no other party still working in it, never resolving a merge conflict). Never the main checkout's own work on a branch other than the target (it is the operator's, and may sit on any branch: "The integration branch" below): no checkpoint, readiness probe or automatic landing there; `mascc land` run there still lands it. A harness without hooks ends a turn through the SDK (`hook` with a `Stop` payload, or `endTurn()`). |
| `automation.ready_check` | `validate` \| `full` | `validate` | What the background readiness check runs. |
| `automation.lander` | `agent` \| `harness` | `agent` | Who runs the landing when mascc doesn't land by itself. `agent`: the readiness notice ("Ready to land into …") tells the agent to run `mascc land` (with `manual`) or that mascc lands at the end (with `on-done`). `harness`: the harness lands (a merge button, or its end of turn): no notice tells the agent to run `mascc land` or to commit (no "Ready to land" notice, no "a good point to commit" checkpoint note, no "`mascc land` runs them"), no text given to the agent names a mascc command, unless `warn.commands` is `on` for the read commands (the hook's answer and the SDKs' `invalidations()` and `format()`: no "See their current code: `mascc diff --uncommitted …`", no "`mascc check` says whether …", no "run `mascc check --live`", no "See them: `mascc status --warnings`"; the rest of each sentence stays), a write after a prepare tells the agent nothing (the transaction's `unprepare` event, which `Watch` streams and TypeScript's `on('unprepared')` hears, tells the harness that a review prepared before is void), and when a readiness check finds the work ready, the transaction gets the event `ready_to_land` (detail: `target`, `tip`, `targetTip`, `branch`, `checksSkipped`), which `Watch` streams and the SDKs pass to their listeners (TypeScript `on('ready')`, Python `on_event`). Either way, "ready to land" is said once per state: not again while the work stays ready, whatever it commits; again after it was not ready. |
| `automation.green` | array of regexps, or `null` | `null` | Commands that count as passing tests. Each must compile as a JavaScript regular expression. |
| `automation.hold` | duration, or zero | `0s` | With `landing: auto`, wait this long after a boundary. |
| `automation.owners` | object | `{}` | Settings for the work of one owner: `{"<owner>": {…}}`, with the `automation` keys above (not `owners`). The owner is the person a harness names for its sessions (`begin({ owner })` in the SDKs, `MASCC_OWNER` for hooks; over TCP, the token's user), matched exactly (surrounding spaces aside). The owner of a workspace's work is the workspace's user: the first owner named for a session there (else, for an event, the owner its harness names). For that work, the owner's settings replace the general ones, key by key: in the hook (the end of a turn, notices, the sync), in the background runner, and in `mascc status`. Example (a harness's auto merge: the project owner's work lands at each turn end, everyone else's by the merge button): `{"landing": "manual", "owners": {"alice u1": {"landing": "on-turn"}}}`. Layers merge key by key, per owner. `mascc policy show` prints one line per owner (`owner alice u1: landing on-turn`); `--json` has `automation.owners.<owner>` with every key, as in effect for that owner. |
| `branches.remote` | remote name | `origin` | The outer level ([cli.md](cli.md#mascc-branch)): the shared remote the branches are pushed to. |
| `branches.target` | branch name | unset: `main`, else `master`, as the remote or the repository has it | The branch the branches land into (through pull requests). Not the inner level's `target`: agents land into `feature/alice`, `feature/alice` lands into `main`. |
| `branches.fetch_interval` | duration, or `"off"` / `"0"` / `0` | `"5m"` | How often the background runner fetches the other branches' summaries and tells this machine's agents what concerns them ([daemon.md](daemon.md)), while agents work here, in a repository where `mascc branch publish`, `private` or `fetch` ran once. `off`: never (`mascc branch fetch` still works). Shown as `fetch_interval_ms`. |
| `branches.publish` | array of branch-name globs | `[]` | Branches that are **sources** without a command: they publish their summary, so the other branches are told what they change ([cli.md](cli.md#mascc-branch), "Which branches are sources"). Example: `["feature/*"]`. A branch no rule names only listens. |
| `branches.private` | array of branch-name globs | `[]` | Branches that are never sources by the policy, also when `branches.publish` names them (private wins). Example: `["spike/*", "exp/*"]`. The owner's `mascc branch publish` and an open pull request are stronger. |
| `branches.dormant_after` | duration, or `"off"` / `"0"` / `0` | `"14d"` | A source whose summary has not moved for this long is **dormant**: this machine gives no news from it until it moves again (a new push). `off`: never dormant. Shown as `dormant_after_ms`. |
| `branches.pull_requests` | `off` \| `gh` | `off` | Where mascc learns that a branch has an open pull request into the target (which makes it a source). `gh`: it runs the GitHub CLI (`gh pr list --head <branch> --base <target> --state open`) in the clone, with `gh`'s own login, at most 10 s, at a `publish --hook` and a fetch, never in an agent's hook; a failure means "can't tell". mascc itself holds no credentials and calls no API. |
| `sync.transport` | `off` \| `git` \| `command` | `off` | Distributed coordination ([distributed.md](distributed.md#5-the-sync)): how this host's log reaches the others. `git`: the remote's URL with git's own credentials; `command`: the host's program (`sync.command`). With `git` or `command`, the end of a turn or session, a `prepare` and a `land` push this host's news at once; `off`: only `mascc sync` exchanges (over git, unless told otherwise). |
| `sync.command` | command line | unset | The host's program for `sync.transport: command`, run through `sh -c` as `<command> fetch\|push <objects dir> <refspec>…`, once per fetch and once per push, in the store's object database with `GIT_DIR` set to it: it moves the refs with its own credential. Exit 0 is success. |
| `sync.remote` | remote name or URL | `origin` | The remote the refs go to and come from. |
| `sync.interval` | duration (`"2s"`, `"500ms"`) | `"2s"` | The daemon's (`mascc sync`) interval between exchanges. Hosts that mint a credential per operation should not use the daemon: they sync at turn end plus a slow timer (`mascc sync --once` every 30–60 s). Shown as `interval_ms`. |
| `sync.idle_interval` | duration | `"10s"` | The daemon's interval after an exchange that brought and sent nothing new; also the most a host's log goes without a push (the heartbeat: an empty batch). Shown as `idle_interval_ms`. |
| `sync.content` | `full` \| `metadata` | `full` | What of a work may leave this host ([distributed.md](distributed.md#7-content-policy)). `metadata`: no file content (paths, line ranges, blob ids and the symbol lists this host computes; no work-in-progress commits). **It only tightens**: the host decides (`MASCC_SYNC_CONTENT`, `--content` of `workspace attach` and `sync`), and a policy file can raise nothing to `full`; across the policy's layers, one `metadata` wins over another's `full`. |
| `automation.sync` | `off` \| `advise` \| `auto` | `auto` | What happens in a workspace when relevant work lands. The environment variable `MASCC_SYNC` overrides it for one process. |

### Profiles

A profile is a named preset of the keys below. A key that a policy layer (the committed file, the local file, or a policy given to the SDK) sets itself wins over the profile, whichever layer names the profile; the last layer that names a profile chooses it (so a local `"profile": "awareness"` undoes a committed `"isolation"`). `mascc policy show` prints the effective values; `--json` has `profile` and `from_profile`, the keys whose value is the profile's (`signals.delivery.<kind>` one by one); the text has a `profile:` line (only when the profile is not `awareness`) and marks the keys the profile set.

| Key | `awareness` (default) | `isolation` |
|---|---|---|
| `signals.delivery.<kind>` | unset (the tiers) | `silent` for every kind but `refresh` (the sync digest) and `landing` (the landing result), which stay with their tiers |
| `signals.sync_digest` | `false` | `true` |
| `signals.events` | `all` | `owners` (what open work reads and writes goes only to its owner and the observers) |
| `signals.arrival` | `true` | `false` (no news of others' open work: works meet at the sync and the landing) |
| `warn.enabled` | `true` | `true` (the digest and the landing result are delivered; live warnings are silent by their delivery level, and still recorded: `mascc status --warnings`, SDK listeners that ask for silent ones) |
| `automation.lander` | `agent` | `harness` |
| `landing.conflict_markers` | `true` | `true` |
| `automation.landing` | `on-done` | not set: the project's (`manual` for a merge button, `on-turn` for a merge after every turn) |

`awareness` is today's defaults: "many agents, one goal" and, with the outer level (coordination between branches, [cli.md](cli.md#mascc-branch)), the distributed workload. `isolation` is "isolated collaboration": users on one project, each with an agent and a workspace, meeting at the sync and at the landing. Nothing of `isolation` needs hooks: the landing judges work no hook saw from its diff ([cli.md](cli.md#mascc-land), "Work no hook saw"); with hooks, reads are used too.

**Durations** are strings: a positive whole number and one unit `s`, `m`, `h` or `d` (`"90s"`, `"30m"`, `"2h"`, `"1d"`); spaces around it are ignored. Zero is an error, except for `automation.hold`, which also accepts `"0"` and `"0s"`.

**Branch-name globs** (`branches.publish`, `branches.private`) match the whole branch name (without `refs/heads/`): `*` and `?` inside one segment (between `/`), `**` as a whole segment any number of segments, a trailing `/` everything under it. `feature/*` matches `feature/alice`, not `feature/a/b` or `team/feature/alice`. Not allowed: an empty string, spaces, a backslash, a leading `!`. An upper layer's array replaces a lower one's.

**Globs** in `paths` (and in `workspaces.allow_reads`, `workspaces.allow_writes` and `workspaces.trace_ignore`): `*` matches inside one path segment, `**` as a whole segment matches any number of segments (also zero), `?` one character except `/`, a trailing `/` means everything under the directory, a leading `/` is ignored, and a glob without `/` matches the file name at any depth. Everything else is literal. Not allowed: `""`, `"/"`, a leading `!` (negation), a backslash. A path is matched workspace-relative, without a leading `./`.

## The integration branch

The **integration branch** (the target) is where a work lands and what its snapshot, its warnings and its readiness are measured against. It is the repository's, chosen on purpose, never just the branch a checkout happens to have checked out: a main checkout may sit for days on an old preservation branch, many releases behind, while agents work in worktrees. For a work, first match wins:

1. `--target` (`land`, `check`, `prepare`, `worktree new`, `workspace attach`, …);
2. the target recorded for its workspace when mascc created or recorded it (`mascc worktree new`, the WorktreeCreate hook, the `post-checkout` hook, an attach; [store.md](store.md) `workspace.target`);
3. the policy's `target`;
4. the branch its branch was created from, by name, in the branch's reflog (`branch: Created from feature-x`, as `git worktree add -b agent <dir> feature-x` writes it; not `Created from HEAD`), when that branch still exists: work branched from a feature branch on purpose lands there;
5. the target `mascc setup` recorded (`meta` `target`, [cli.md](cli.md#mascc-setup)): the repository's default branch at setup, or `mascc setup --target <branch>`;
6. the repository's default branch: the branch `refs/remotes/origin/HEAD` names, when the repository has a branch of that name; else `main`; else `master`;
7. only for a repository with none of these, the branch the main checkout has checked out.

The main checkout's branch counts nowhere else. When it is not the target, nothing changes for the works: their warnings, `Ready to land into <target>` and landings use the target; `mascc status` says once that the main checkout is elsewhere ([cli.md](cli.md#mascc-status)); and the main checkout's own commits are not landed automatically (`automation.landing` above). To develop on a feature branch with agents landing into it, name it: the policy's `target` (the local policy, for this machine only), `mascc setup --target <branch>`, `--target` at `worktree new`, or create the agents' branches from it by name. *Test:* conformance `target.rs`.

## Relevance

`warn.relevance` chooses which agents a live warning goes to (who read, called or wrote what another agent changed). It decides only who is warned; the landing check is the same in every mode.

| Mode | A file a parser reads (Python, TypeScript, JavaScript) | Any other text file |
|---|---|---|
| `auto` (default) | `symbol` | `names` |
| `symbol` | by symbols: only a change that can affect the agent's work (the signature of a function it reads or calls, a function it also changes); the others are recorded, not delivered | by lines |
| `names` | by names, and the parser drops what its structure shows cannot matter (a change inside a body the agent does not see) | by names |
| `lines` | by lines: every change to lines the agent read or changed | by lines |

**By names.** No parser. A change concerns an agent when:
- the agent read or changed the changed lines, or lines within 3 lines of them (compared in the version both started from; when they started from different versions, a read or change concerns it if it holds one of the lines the change removed); or
- a line the agent wrote, or read and then built on (within 3 lines of its own change to that file), in any file, **refers to a name of the change**: a name the change removes, a definition it adds, or, when no name changed (a value did: `timeout: 30` → `timeout: 60`), a definition its lines keep. This connects a change in one file to a use in another: a Markdown heading renamed and a link to its anchor, a settings key renamed and the page or the code that names it; or
- the change adds a reference to a name the agent's own change removes or renames (a link to the heading it renamed, a use of the key it moved), and the reference does not meet a definition the agent's copy of that file still has. This warning has kind `write_skew` and `direction: "outgoing"`, as the landing check's finding ([findings.md](findings.md) `write_skew`).

**The names rule.** A name is a word that stands where names stand; a plain word of a sentence is never one (`feature`, `described`, `number`). The names of a line:
- **Markdown**: a heading defines its anchor, as GitHub makes it (`## Install guide` defines `#install-guide`); a link `[text](target)` (or a reference definition `[x]: target`) refers to the target's anchor (`#install-guide`) and file (`guide.md`; `./` and `../` are dropped). URLs with `://` are left out. Lines in a fenced code block are code.
- **Settings files** (JSON, YAML, TOML, INI): a key defines its key path (`ttl.seconds`), and the same path after the file's name (`cache.ttl.seconds` in `config/cache.json`). A value's names are references.
- **Text in backticks**: the whole span when it is one word (`` `cache.ttl_seconds` ``, `` `--fast` ``), else each word of it (`` `make install` ``: `make`, `install`).
- **Anywhere**: a file name or path (a word with a known file extension, or one that starts with `/`, `./`, `../`, `~/`), a flag (`--fast`), a dot path (`config.get`; not `e.g`), and an identifier by its shape: a word with `_`, camelCase, or letters with digits (`db_host`, `maxFiles`, `h0`).
- **Code** (any other file): also a definition's name (`def connect`, `fn open`, `class Store`; an assignment's target `retention_days = …`) and a call's name (`connect(`), and a string key (`cfg["port"]`, `.get("cache.ttl")`). A plain word in a definition or a call is a *weak* name: as a reference it meets only definitions. A bare identifier outside a string is a *local* name: it does not meet a settings key, which code names in a string.

Names are compared in lower case. A reference refers to a name when one is the same as the other, or ends with it after a dot (`cache.ttl_seconds` and the key `ttl_seconds`; the shorter one must look like an identifier or be a dot path, so a plain key `enabled` meets only `enabled` and `<file>.enabled`), or after a `/` for paths (`../guide.md` and `docs/guide.md`). Anchors are compared whole. A definition in code is referred to only from code of the same language (JavaScript and TypeScript are one; C, C++ and Objective-C one; Java, Kotlin and Scala one; else the file's extension) and from prose and settings files: a Python string `'drop'` is not a use of a Rust `fn drop`. An interface description (`.proto`, `.graphql`, `.thrift`, `.fbs`, `.idl`, `.sql`) is referred to from code of any language (its bindings are generated in the caller's language); a direct binding of one language into another (PyO3, wasm-bindgen, `extern "C"`) is not seen.

The names of a change are, per hunk, those that the removed lines have and the added lines do not (gone), and the other way round (came); a definition that only becomes a value (a key moved into an object on one line) is gone. Of the names that came, only definitions concern other agents (two agents adding a link to the same section do not conflict); the references that came are what the third case above looks at. Left out: names too common in the repository to mean anything: those in at least 20 text files and in more than 10% of the text files of the main checkout's commit (counted once per commit, at most 3,000 files of up to 256 KB).

A warning judged by names has `precision: "names"`, and shows the hunks that concern the agent (at most 3, with 2 lines around each) and how many more the change has. Its text lists the names the change removes and adds, the ones that matched this agent first, at most 3 of each and how many more. Severity: `high` when the agent changed the same lines, a line it wrote refers to a name the change removed, or the change adds a reference to a name the agent's change removes; `medium` for lines near its change, a read of the changed lines (`high` if it has written since), a line it read and built on that refers to a removed name, or a written line that refers to a definition the change added; `low` otherwise. A match by name says only that the change may concern the agent ([findings.md](findings.md) "What a warning carries").

## Signals

The `signals` section says how warnings reach agents. It does not change what blocks a landing (the rules and their levels do).

**Delivery levels**:
- `interrupt`: in the agent's context at its next prompt or tool call.
- `digest`: held, and delivered at the agent's next natural break: a commit, a test run that passes (the hook's boundary signal, whatever `automation.boundaries` says), the end of its turn (Claude Code's or Codex's `Stop`: the digest comes at its next delivery, its next prompt's first tool call), or on request: `mascc status --warnings` in the workspace, or an SDK listener that asks (`Invalidations` with `digest`).
- `silent`: recorded, never put in the agent's context; `mascc status --warnings` lists it (and leaves it recorded), and an SDK listener that asks gets it (`Invalidations` with `silent`). The landing check and the event stream have it as before.

**Tiers.** Every warning is in one tier class, and the class's tier is its delivery level. The defaults come from the calibration on warnings recorded in three projects' real use (a score over how much the work depends on what changed reduced, on that data, to these classes):

| Class | Tier | What |
|---|---|---|
| `ww` | interrupt | Another work changed lines or a file this work wrote (`ww`). |
| `breaks` | interrupt | A change breaks code the work calls, or the work's change breaks another's (`write_skew`, `read_version_mismatch`). |
| `landed_over` | interrupt, exception | The target changed lines this work changed (the landing check's `ww`: "main changed … overlapping your change"). |
| `cannot_land` | interrupt, exception | The landing check found what would reject the work's landing now (a finding at level `error`). |
| `uses` | interrupt, exception | A changed signature or a removed name the work's own code uses, by parse: a symbol it calls whose change its callers depend on (its signature, what it returns, its removal or rename); a name a line it wrote refers to (`warn.relevance` names: in the same package and language, or where one of the two files is not code, a word shared by two crates or by Rust and TypeScript is not a use); a sync's "your calls that still use the old version"; another branch's change to a name its line uses; code it wrote over another work's uncommitted symbol that changed again or was dropped (`dirty_read` of a dependency), or an aborted work whose version its code uses. |
| `sync_conflict` | interrupt, exception | mascc's sync into the workspace conflicts or failed (`refresh` `not_clean`, `git_failed`, `unkept`, `workspace_broken`). |
| `landing_rejected` | interrupt, exception | A landing rejected (or partly), told to an agent that lands (below). |
| `subscription`, `checkpoint` | interrupt | What a subscription asked for; a checkpoint note (made at a boundary). |
| `shared_checkout_first` | interrupt | "Another agent is in this checkout", the first time a session is told. |
| `duplicate_same_file` | interrupt | Another open work defines the same new names in the same file, and neither has landed (`duplicate`, [findings.md](findings.md)): the duplicate is about to be a conflict. |
| `idle` | digest | A warning about the change of a work nothing was heard of for `warn.idle_after` ([store.md](store.md) §5.4) that would be `ww`, `breaks`, `uses`, `stale_read`, `phantom`, `duplicate`, `duplicate_same_file` or `other`: told at a break, at most `low`. |
| `stale_read` | digest | Another work changed what this work only read (`stale_read`, by symbols or names, that is not `uses`). |
| `sync` | digest | The other sync notices (`refresh`: merged, pending, skipped). |
| `shared_checkout` | digest | "Another agent is in this checkout" after the first time. |
| `duplicate` | digest | The other duplicates: the same new names in other files, or the same new lines (`duplicate`). |
| `phantom`, `landing`, `other` | digest | Phantoms; landing notices to an agent that lands; everything else (`opaque`, `dirty_read` of the landing check, `branch` not `uses`). |
| `cross_workspace` | silent | A read of another workspace, by itself (`isolation_violation` `cross_workspace`). |
| `other_role` | silent | A landing notice to an agent that doesn't land. |
| `moot` | silent | Moot when it would be delivered (below). |

An agent **lands** when its harness doesn't (`automation.lander` is not `harness`) and it ran `mascc land` itself, or no session of the repository did (no coordinator lands for it). A warning is **moot** when the work it is about was aborted; when it rests on a read (`stale_read`, `phantom`, `dirty_read`) made while that work was uncommitted and the work has landed since (its landing tells the agent anew: the sync, the landing check's own warnings); or when it is a stale read and the agent read the file again where it can see the change (the other work is in its checkout, or landed); or when it is a stale read of what the work only read (tier class `stale_read`) and the work's newest access of the file came more than `warn.reads_fade_after` before the warning was queued (`moot: faded read`: it read the file long before the change, so it is old news; a stale read its code uses, or whose text says its change uses or refers to what changed, is never faded); or when the other, still open, work is dormant ([store.md](store.md) §5.4: nothing heard of it for `warn.dormant_after`; `moot: dormant`); or when it is a live write-write or stale read (`ww`, `stale_read` from recorded writes) about a file whose copy in the other, still open, work is byte for byte its integration branch's at delivery (it undid its change, or the branch has the same change: nothing to account for; `moot: no change`). Never moot: notices about the agent's own work (`refresh`, `checkpoint`, `landing`, `subscription`) and those about another work's abort or dropped change. A moot warning at `silent` is marked superseded (`moot: <why>`) and never shown.

Which level a warning gets: `signals.delivery.<kind>` when the policy names its kind (whatever its tier, also when moot); else `signals.tier.<class>` when the policy names its class; else the profile's level for its kind; else its class's tier. A subscription's `kinds` then raise it to `interrupt` (not a moot one). The sync digest (`signals.sync_digest`) interrupts whatever these say.

**Consolidation.** At one delivery, the warnings of one other work in one tier class are one message when there are several (hooks.md "Warning delivery"). Stale reads of what the work only read (tier class `stale_read`, not those whose text says its change uses or refers to what changed) are one message whoever changed the files, when there are three or more; together they take one place of `warn.max_per_delivery`, so all of them come at once.

**Ceiling** (`signals.budget`): mascc counts the deliveries that interrupted a session (one that delivered a warning at `interrupt` outside a natural break) in the last hour. Once they reach the ceiling, what would interrupt waits for the next natural break, except the exceptions (`landed_over`, `cannot_land`, `uses`, `sync_conflict`, `landing_rejected`), and one line says how many wait and how to see them (`mascc status --warnings`); it is said again only when their number changes. The default, 12 an hour, is a backstop: replayed through the tiers, those recorded warnings interrupt a session less than once an hour (0.8 on mascc's own store, against 3.9 before; 0 and 0.9 on the two others).

**Subscriptions** (`signals.subscriptions`): each entry applies to the tasks and agents its `task` and `agent` name (`*` matches any run of characters; unset: all). For them:
- `paths` (globs as in `path_rules`) and `names` (words, any case): another work's change to a matching file, or whose changed lines have a name among their words or names (an anchor without its `#`), is delivered as a notice of kind `subscription` (severity `low`, with its hunks), even when the agent did not read or write anything it touches;
- `kinds`: warnings of these kinds are delivered at `interrupt` whatever `signals.delivery` says.

An SDK listener gives the same filter (paths, names, kinds) with `Invalidations` and `Watch` ([grpc.md](grpc.md)): the coordinator sends only what matches, and keeps the rest queued.

## Rules and isolation

Every finding id is a rule ([findings.md](findings.md)). A rule entry is a level, or `[level]`, or `[level, options]`:
- `"error"`: reported, and blocks the landing (`check` and `prepare` exit 1) for findings at or above `min_severity`; lower findings are reported at `"warn"`. A finding of severity `info` is never `"error"`.
- `"warn"`: reported, never blocks.
- `"off"`: not reported (and may not be computed).

| Rule | Options (default) |
|---|---|
| `ww`, `stale_read`, `read_version_mismatch`, `phantom`, `isolation_violation`, `opaque` | `min_severity` (`"high"`) |
| `dirty_read` | `min_severity` (`"high"`), `contention`: `"stall"` (wait for the writer to land) \| `"reject"` |
| `write_skew` | `min_severity` (`"high"`), `direction`: `"both"` \| `"incoming"` \| `"outgoing"` (the direction not named is off) |

An option a rule does not have is an error (`unknown key`).

**Effective level of each rule per preset** (with no `rules` entries):

| Rule | `serializable` (default) | `snapshot` | `read-committed` |
|---|---|---|---|
| `ww` | error | error | error |
| `dirty_read` | error | error | error |
| `stale_read` | error | warn | warn |
| `read_version_mismatch` | error | warn | warn |
| `write_skew` | error | warn | warn |
| `phantom` | error | warn | warn |
| `isolation_violation` | error (own default) | error (own default) | error (own default) |
| `opaque` | warn (own default) | warn (own default) | warn (own default) |
| **`landing.reads`** (what the landing checks) | `read-set`: each changed line against the version of each interface it was written from, and against the target | `snapshot`: reads against the work's snapshot base | `read-committed`: each read against the latest committed version |

`isolation_violation` and `opaque` are not set by the preset. All rules have `min_severity: "high"` by default, so in practice only `high` findings block.

## Errors

The policy is validated when it is loaded. The first error stops validation. The message is one line:

```
<file>: <json path>: <message>
```

`<file>` is the absolute path of the file (for the landing: `<target>:.mascc/policy.json`; for the SDK layer: its source name). `<json path>` uses dots and `[i]` (`landing.contention.max_wait`, `path_rules[0].paths[1]`, `rules.dirty_read[1].contention`); it is left out for errors about the whole file. Typical messages:

- `invalid JSON: <parser message>` (no json path)
- `cannot read: <reason>`
- `version: missing (expected 1)`, `version: unsupported version 2 (expected 1)`
- `<key>: unknown key (expected one of: <keys, comma-separated>)`
- `<key>: expected one of <values, comma-separated>, got <value>`
- `<key>: expected true or false, got <value>`
- `<key>: expected a duration like "90s", "30m", "2h" or "1d", got <value>`

`<value>` is the JSON value, or `an array`, `an object`, `null`, `nothing`.

### What an invalid policy does

| Reader | On an invalid policy |
|---|---|
| `mascc hook` | Uses the built-in defaults, appends the error to `errors.log` in the state directory, and exits 0. A bad policy never fails the agent. |
| `mascc policy show`, `policy test`, `policy validate` | Prints the message on stderr, exits **1**. |
| `mascc land` | Prints `mascc land: <message>` on stderr, exits **2**. |
| `mascc workspace` | Prints `mascc workspace: <message>` on stderr, exits **2**. |
| `mascc test-status` | Prints the message on stderr, exits **2**. |
| `mascc check`, `mascc prepare` | Prints `mascc check: <message>` (or `mascc prepare: …`) on stderr, exits **2**. No fallback. |
| SDK | Throws `PolicyError` (exported). |

## The policy `mascc setup` writes

`mascc setup` (not with `--no-hooks` or `--no-policy`) writes `.mascc/policy.json` in the main checkout (else the current one) only when there is no policy yet: no file there or in the current workspace, no local policy, and none committed at `HEAD`. It never overwrites. Its content (the `$comment` lines are informative):

```json
{
  "$comment": ["…"],
  "version": 1,
  "isolation": "serializable",
  "default_action": "warn",
  "warn": { "enabled": true, "relevance": "auto" },
  "landing": { "checks": [] },
  "workspaces": { "shared": "warn" },
  "automation": { "boundaries": "assisted", "landing": "on-done" }
}
```

It must validate against `schemas/policy.json`, and its effective policy equals the built-in defaults. `mascc policy init [--local]` writes a longer example (never overwrites; exit 1 if the file exists), which must also validate.
