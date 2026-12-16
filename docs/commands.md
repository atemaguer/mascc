# Commands

The `mascc` binary includes two independent command families.

- [Board and task commands](#the-board) coordinate messages, decisions, dependencies and claims in a project. They work outside Git. [Run a review workflow](../README.md#try-the-board).
- [stig commands](#setup) track work in Git repositories. Use them to inspect changes, respond to warnings and check work before landing it. See [stig concepts](concepts.md) for the terminology.

Use `--help` on a command for its options. Most commands support `--json`. The [CLI specification](../spec/cli.md) documents output and exit codes.

- [Setup](#setup)
- [Workspaces and sessions](#workspaces-and-sessions)
- [Observing](#observing)
- [Conflicts](#conflicts)
- [Other agents' changes](#other-agents-changes)
- [Landing](#landing)
- [Boundaries and automatic landing](#boundaries-and-automatic-landing)
- [Warnings and write locks](#warnings-and-write-locks)
- [Analysis](#analysis)
- [The board](#the-board)
- [Other commands](#other-commands)

## Setup

```bash
mascc setup [--agent claude-code|codex|all] [--scope local|project|user] [--dry-run] [--verbose]
            [--no-workspaces] [--no-git-hooks] [--no-policy] [--no-hooks] [--print] [--force]
            [--landing on-done|on-turn|auto|manual] [--target <branch>]
mascc uninstall [--agent …] [--scope … | --all] [--dry-run] [--git-hooks]
```

Run `mascc setup` once in a repository. Without options, it does everything:
1. It enables mascc for the repository. mascc keeps its data in `~/.mascc/repos/<repo>-<id>/`.
2. It finds the harnesses that are installed: Claude Code (`~/.claude`, or `claude` on the `PATH`) and Codex (`~/.codex`, or `codex` on the `PATH`). It installs the hooks of each one in every workspace. If it finds neither, it installs the Claude Code hooks.
3. For Claude Code, it also installs the `WorktreeCreate` and `WorktreeRemove` hooks (see below). For Codex, it lets git write in each workspace under Codex's sandbox (see below).
4. It installs git hooks: `post-merge`, `post-rewrite` and `post-commit` warn agents when work lands; `post-checkout` records each new workspace and copies the agent hooks into it. mascc's own git work (a landing's candidate checkouts and commits) runs no git hooks; after a landing, the checkout that has the target checked out runs its `post-merge` once, as `git merge` would. `mascc worktree adopt` refuses a landing's candidate checkout.
5. It writes `.mascc/policy.json` with the default settings, if the repository has no policy. Landing uses the committed target policy plus local overrides. To activate the generated file for landings, commit it on the integration branch (`git add -f .mascc/policy.json`: see the next step).
6. It records the integration branch, where agents' work lands: the remote's default branch (`origin/HEAD`), else `main`, else `master`, whatever branch your checkout is on now. A later setup keeps it; `--target <branch>` changes it. The policy's `target` still wins. See [Integration branch](concepts.md#integration-branch).
7. It keeps the files it writes into the workspaces out of `git status`, so that an agent does not commit them: `.claude/settings.local.json`, `.codex/hooks.json`, `.codex/config.toml` and `.mascc/policy.json` go into the repository's local exclude file (`.git/info/exclude`, shared by every worktree), each line under a `# mascc …` comment. Only these files, never a whole directory, so your own files in `.codex/` or `.mascc/` still show. A file git tracks, or one your `.gitignore` already ignores, gets no line. The summary says what it added (`Local exclude (<file>): added …`). `mascc uninstall` removes exactly these lines; mascc never changes your `.gitignore`.

It prints a short summary and ends with "Done. Start your agents as usual." Run it again at any time: it changes only what is not up to date, and it replaces hooks from older versions. With `--verbose` (and with `--dry-run`), it lists every file.

The summary says which landing mode is in effect (`automation.landing`) and what it means, in one sentence: `Landing: on-done (the default): committed work lands when its session ends; for a coordinator who lands, set automation.landing: manual`. If you (or your harness) decide when work lands, run `mascc setup --landing manual`.

The options are for unusual cases:
- **`--agent`**: install the hooks of this harness only (`claude-code`, `codex` or `all`), instead of the ones it finds.
- **`--scope`**: where the agent hooks go:

  | `--scope` | Claude Code | Codex |
  |---|---|---|
  | `local` (default) | `.claude/settings.local.json` in every workspace | `.codex/hooks.json` in every workspace |
  | `project` | `.claude/settings.json` (commit this file) | `.codex/hooks.json` |
  | `user` | `~/.claude/settings.json` (does nothing in repositories where mascc is not enabled) | `~/.codex/hooks.json` |

  Local hook files are kept out of `git status` in every workspace through Git’s shared exclude file (step 6 above); mascc does not change your `.gitignore`. At `user` scope, the workspace hooks are installed only with `--workspaces`, because they would replace Claude Code's workspace handling in every repository.
- **`--no-workspaces`**: no `WorktreeCreate`/`WorktreeRemove` hooks. Claude Code then creates its workspaces itself, from `origin/main`; mascc still records them through the `post-checkout` hook.
- **`--no-git-hooks`**, **`--no-policy`**: skip the git hooks, or the policy file.
- **`--landing on-done|on-turn|auto|manual`**: set the landing mode in the local policy (not committed; it wins over `.mascc/policy.json`). `on-done`: committed work lands when its session ends (the default); `on-turn`: at the end of each turn; `auto`: as soon as it is ready; `manual`: only `mascc land` (or the SDK's `commit()`) lands, for a coordinator who checks work first.
- **`--no-hooks`**: only enable the repository. Add `--git-hooks` to install the git hooks too.
- **`--force`**: write the git hooks into `core.hooksPath` when it is set (husky, lefthook, …). Without it, `mascc setup` skips the git hooks there and says so.
- **`--print`**: print the agent hooks as JSON, for `claude --settings <file>`, and change nothing. Add `--workspaces` for the workspace hooks.
- **`--dry-run`**: list the files that would change, and write nothing.

`--git-hooks` and `--workspaces` are still accepted, for older scripts.

The workspace hooks make Claude Code create and remove its workspaces through mascc. Each new workspace gets its own branch, `mascc/<name>`, from the integration branch.
- When Claude Code removes a workspace (for example, when you leave a `claude --worktree` session and choose to remove it), mascc removes the workspace. It also deletes the branch, but only if the branch has no commits of its own. A branch with work that has not landed is always kept.
- When a subagent with `isolation: worktree` finishes, Claude Code keeps its workspace and does not tell mascc. So mascc cleans up when the session ends: it removes each subagent workspace that has no changed or untracked files and no new commits, together with its branch. It keeps the others, so their work can land.
- If a session stops without ending normally (for example, it crashes), run `mascc workspace prune` to remove the clean workspaces that are left.
- mascc records each of these steps in its database (the `lifecycle` table), including why it kept a workspace.

Codex runs new hooks only after you trust them. Use `/hooks` in Codex, or `--dangerously-bypass-hook-trust` in automation. A workspace that the Codex app creates gets its own copy of `.codex/hooks.json`; if Codex asks you to trust the hooks there too, do so, or install the Codex hooks with `--scope user`.

**Codex's sandbox and git worktrees.** By default, Codex runs commands in its `workspace-write` sandbox: they may write only in the workspace (and in the temporary directories). In a linked worktree, git keeps its data outside the workspace: the objects and branches in the repository's git directory (`git rev-parse --git-common-dir`), and the workspace's `HEAD`, `ORIG_HEAD` and index in `.git/worktrees/<name>`. Codex also keeps a workspace's own git directory read-only. So `git merge`, `git commit` and `git rebase` fail with "Operation not permitted" or "unable to lock". This is a problem, because mascc's warnings ask the agent to bring the main branch in (`git merge --autostash main`). So, for Codex, `mascc setup` adds a short block to `.codex/config.toml` in every workspace: `sandbox_workspace_write.writable_roots` with the repository's git directory and the workspace's own one (and the writable roots of your `~/.codex/config.toml`, because the project's list replaces them). Your other settings stay. mascc does not change a `.codex/config.toml` that git tracks, or one that has its own `[sandbox_workspace_write]` table: then it tells you which paths to add. Codex uses a project's `.codex/config.toml` only after you trust the project: trust the repository when Codex asks (trusting the main checkout covers its workspaces). `mascc setup --print` shows the block (on stderr), and `mascc uninstall` removes it. If git still cannot write, a Codex agent is told to say so, and not to continue with the old code. For `codex exec`, `--add-dir <dir>` for the same two directories does the same.

`mascc uninstall` removes mascc's agent hooks, Codex's sandbox block, its blocks in the git hooks, and the lines `mascc setup` added to the local exclude file (those of the agents it uninstalls; `.mascc/policy.json`'s when it uninstalls every agent at `local` scope; the policy file itself stays), and keeps your other settings, hooks and exclude rules. With `--agent` or `--scope`, it removes only those agent hooks, and the git hooks only with `--git-hooks`. It never deletes mascc's data.

## Workspaces and sessions

A **workspace** is an isolated copy of the repository where one agent's work happens. Each workspace has an id (`ws-` and 16 hexadecimal digits) and a **kind**. There are two kinds today. `git-worktree` is a git worktree of your checkout, on your machine (the main checkout is one too). `clone` is a separate git clone of a shared remote: mascc learns what is uncommitted in it only from what it sends to the remote, and it lands by pushing to the remote. A sandbox kind will come later; the commands below work for every kind.

You don't need to create workspaces yourself. mascc notices agents as they start:
- **A workspace made by the harness.** Claude Code's workspaces go through the workspace hooks. Any other workspace (from the Codex app, from Claude Code without the workspace hooks, or from `git worktree add`) is recorded by the `post-checkout` git hook when git creates it, or when the first session starts in it. mascc records its branch, its base and its integration branch, as `mascc worktree new` would, and copies the agent hooks into it. Nothing has to be run inside the new workspace.
- **A second session in the same checkout.** When a session starts in a checkout (the main checkout or any workspace) where another session is working, that checkout is in *shared mode* for as long as both work there. A session counts as working if it has not ended, was active in the last two hours, and has not finished its turn and stayed idle since. In shared mode:
  - The new agent is told once, in one sentence, that another agent is working in the same checkout. The other agent is told on its next tool call.
  - mascc records everything as usual. When both agents change the same file, both are warned, with severity high, because they can overwrite each other's edits. When one changes a file that the other read, the other is told to read it again. Changes left by a session that has ended are not reported.
  - Write locks apply between the two sessions if the policy asks for them (`default_action: deny`, or a `deny` rule).
  - Work on the integration branch is not landed (there is nothing to land into). In a workspace, the work lands only when the last session there ends.
- **`workspaces.shared: "steer"`.** Instead of shared mode, mascc creates a workspace for the new session (`mascc/session-…`, from the integration branch) and tells the agent, in its first context, to do its work there. A hook cannot change a session's working directory, so this **relies on the agent following the instruction**. It works well with Claude Code, whose Read, Edit and Write tools take absolute paths: the agent is told to use absolute paths under the new workspace, and to start shell commands with `cd <workspace> &&`. mascc records the session's work in its workspace, whatever its working directory is. After a context compaction, the agent is reminded of the path. When the session ends, its committed work lands (with `automation.landing: on-done`), and the workspace is removed if it holds nothing to lose.

**Codex.** Codex has the same `SessionStart`, `SessionEnd`, `Stop`, `UserPromptSubmit` and subagent events, and mascc handles them in the same way. Codex has no `WorktreeCreate` event (the Codex app creates its workspaces itself): mascc records those through the `post-checkout` git hook and at `SessionStart`. Codex has no `CwdChanged` event either. With `steer`, a Codex agent is also reminded of its workspace at its first tool call, in case its `SessionStart` context was not shown; Codex's shell tool takes a working directory, and `apply_patch` paths must then be absolute or start with the `cd`.

```bash
mascc worktree new [<name>] [--task <id>] [--target <branch>] [--dir <path>]
mascc workspace list
mascc workspace show [<id> | <path>]
mascc workspace remove <id> | <path>
mascc workspace prune [--dry-run]
mascc workspace new --kind clone [<name>] [--remote <path or URL>] [--branch <branch>] [--from <commit>]
mascc workspace publish [--background]
```

These commands are for orchestrators and scripts.

**`worktree new`** makes a workspace of kind `git-worktree`: it creates a branch, `mascc/<name>`, at the latest commit of the integration branch, puts the git worktree outside the repository, in `<repo>.worktrees/<name>`, and copies the mascc hooks of the current workspace into it. The last line of output is the path, so a script can use it:

```bash
cd "$(mascc worktree new --task T-12 | tail -1)"
```

**`workspace new --kind clone <name>`** makes a clone: a new git clone of the repository's shared remote, in `<repo>.clones/<name>`, on a new branch `mascc/<name>` (`--branch` to choose it) from the integration branch (`--from` to choose a commit), with the mascc hooks of the current workspace. The first clone fixes the remote: `--remote <path or URL>`, or by default a bare repository that mascc makes in the repository's state directory. mascc does not use your `origin` unless you name it with `--remote`, because landing a clone pushes to the remote's integration branch. Once a repository has clones, every landing pushes to the remote, and your main checkout's branch follows it. A commit you make yourself on that branch in the main checkout is pushed too. If the remote's branch moved at the same time (another landing), mascc merges the two and pushes the merge, so your commit is not lost; if they conflict, your commit stays on your branch and as `refs/mascc/unpushed/<branch>`, the remote's branch is the integration branch, and mascc's error log asks you to merge them by hand.

```bash
cd "$(mascc workspace new --kind clone feature-x | tail -1)"
```

An agent in a clone works as in a worktree. What it changed is sent to the remote after each write (at most once per `workspaces.publish_interval`, 1 s by default), and the integration branch is fetched when it moves. A background process per clone does both (`mascc workspace publish --background`, which the hooks start), so the hooks never wait for the remote; at the end of each turn the hook sends the clone's state itself before it answers. **`workspace publish`** sends it now, for a harness that writes files without hooks. Your main checkout keeps a copy of the clone's branch (same name), at the commit the clone last sent, and that is what a landing lands. mascc only moves that copy forward, or to follow the clone's own amend, rebase or reset. If you fetch or push a newer commit there yourself, mascc leaves it there and says so in its error log, including the `git update-ref` command that would put the copy back at the clone's sent commit.

**`list`** shows each workspace's branch, who created it, where its work will land, and its open work. It also warns about a workspace that started from commits the integration branch doesn't have. **`show`** shows one workspace (by default the one you are in), with its id, kind and machine. Name a workspace by its id, or, for a git worktree, by any directory inside it.

**`remove`** deletes a workspace. For a git worktree: if mascc created it and its branch has no commits of its own, the branch is deleted too. Otherwise the branch is kept, so work that hasn't landed is not lost. For a clone: what it sent to the remote is deleted, and its directory too; its branch in your checkout is deleted too when it has no commits of its own, as for a worktree. A workspace of another kind is only forgotten: its files belong to the harness that made it.

**`prune`** removes the git worktrees that mascc created and that hold nothing to lose: no changed or untracked files, no new commits, and no running agent session in them. Their branches are deleted too. The workspaces that have work stay, and `prune` says why. Use `--dry-run` to see the list first.

(`mascc worktree adopt` is what the `post-checkout` hook runs; you don't need it.)

mascc also handles workspaces with an unusual start:
- A workspace on a detached HEAD (the Codex default) gets a `mascc/…` branch when it lands.
- A workspace that started from a different branch is rejected at landing, with the rebase command that fixes it. This happens with Claude Code's own workspaces (without the workspace hooks), which start from `origin/main`, even if you work on another branch.

## Observing

```bash
mascc status [--verbose]
mascc status (--task <key> | --all) [--repo <dir>] [--json]
mascc findings (--task <key> | --all [--attached] [--hosts]) [--since <cursor>] [--repo <dir>] [--json]
mascc log [-n <n>] [--since 30m] [--until <t>] [--reverse] [--oneline] [--session <id>] [--agent <name>]
          [--workspace <w>] [--tool <name>] [--accesses] [--follow] [--json] [-- <path>...]
mascc sessions [--since 1d]
mascc contention [--since 2h] [--all] [--json] [--exit-code]
mascc events [--since <rev>] [--kinds landed,rejected] [--also peeked] [--owner <user>] [--attention off|files|symbols] [--follow] [--json]
```

`mascc status` is the one command you may want to run. It shows:
- **Working now:** the sessions working in each checkout, with their subagents. A checkout with two or more sessions is marked as a shared checkout.
- **Waiting to land:** each workspace with work that is not on its integration branch, and why it waits: uncommitted changes, another session still working there, a rejected landing (with its findings), or ready to land when the session ends.
- **Landed in the last day:** what landed, and how: by mascc automatically, or by `mascc land`.
- Whether the hooks are installed, and recent errors.

`--verbose` adds the store, totals, raw capture, every workspace and hook file, and each open work's last boundary and background check. `--json` prints everything.

`mascc status --warnings` shows the warnings held for your sessions (those waiting for your next commit or passing test run, or held by your interruption ceiling) and delivers them: a verdict first (`Nothing blocks your landing; 2 warnings from 1 other work.`), then one line per warning under the other work, then how to see that work's change (`mascc diff --from <branch>`). Silent warnings (recorded, never delivered) are only counted; `--verbose` shows every warning in full, silent ones too, with its delivery level. In an attached workspace (a directory its host manages) it reads that work's warnings, found by the directory, by `MASCC_WORKSPACE` or by `--task <key>` (with `--repo`, from anywhere): a work with no directory is read that way.

`mascc status --task <key>` shows one task's work, and `mascc status --all` every open work of the repository: its state, agent and labels, the files it read and wrote, its last activity, the warnings waiting for it, and for a checkout another program manages whether a directory is attached and when it was last attached ([host-managed-checkouts.md](host-managed-checkouts.md)). They work from any directory of the repository, or with `--repo`.

`mascc findings --task <key>` lists the warnings waiting for one task's work, and `mascc findings --all` those of every open work, for a program that runs agents and wants to know, between their turns, whether to wake one: the same warning objects as the hook's answer under `MASCC_ANSWER=full` (an `id`, a `severity` `conflict` or `awareness`, where, and the other work), and a `cursor`. Pass the cursor back with `--since` to get only what is new after it. Reading the list marks nothing delivered: the agent still hears each warning from its next hook ([host-managed-checkouts.md](host-managed-checkouts.md)). With several machines syncing ([several-machines.md](several-machines.md)), `--all --hosts` also lists the warnings the other machines delivered to their own sessions.

`mascc log` works like `git log`, for tool calls instead of commits. It shows the tool calls of all workspaces, **newest first**:
- **`-n <n>`** (or `--max-count <n>`): only the newest n calls (default 50).
- **`--since <t>`**, **`--until <t>`**: only the calls in this time. A time is `30s`, `15m`, `2h`, `1d`, or an ISO date.
- **`--reverse`**: oldest first.
- **`--oneline`**: one short line for each call: its id, workspace, tool, status and what it accessed.
- **`--session <id>`**: only the calls of sessions whose id starts with this.
- **`--agent <name>`**: only the calls of an agent, by its name (the session's label), its kind (`generic`, `claude-code`, `codex`) or its subagent type. The calls of its subagents count too.
- **`-- <path>...`**: only the calls that accessed these files, or files in these directories. Paths are relative to the current directory, as in git.
- **`--workspace <w>`**, **`--tool <name>`**, **`--path <s>`** (a part of a path): more filters.
- **`--json`**: the calls as JSON, in the same order. **`--follow`** keeps printing new calls as they come (oldest first, as they happen).

```
$ mascc log
12:25:00.215 wt-b(b) bob-s2   Edit ✓ W src/app.py:L1→L1 5ms
12:25:00.090 wt-a(a) alice-s1 Read ✓ R src/app.py:L1-6 5ms
12:25:00.030 wt-a(a) alice-s1 Grep ✓ P foo in . (1 match) (+2) 5ms

$ mascc log --oneline -n 2 -- src/app.py
17 wt-b(b) Edit ✓ W src/app.py:L1→L1
16 wt-a(a) Read ✓ R src/app.py:L1-6

$ mascc contention
src/app.py  2 writers, since 12:25:00 (3 min ago)
  writer  alice-s1  wt-a(a)  alice  txn #1  since 12:24:58 (3 min ago)  R L1-6, W L1→L1
  writer  bob-s2    wt-b(b)  bob    txn #2  since 12:25:00 (3 min ago)  R L1-6, W L1→L1
  write-write conflict  alice-s1 and bob-s2 both wrote (alice-s1 first): overlapping lines L1

src/app.py: foo  2 writers, since 12:25:00 (3 min ago)
  writer  alice-s1  wt-a(a)  alice  txn #1  since 12:24:58 (3 min ago)
  writer  bob-s2    wt-b(b)  bob    txn #2  since 12:25:00 (3 min ago)
```

`mascc contention` shows what the active work contends for: the files and the symbols (functions, classes, …) that have more than one writer, or a reader and a writer. Active work is work in open transactions: not landed and not aborted. `--all` also counts work that has ended.
- For each file or symbol: how many writers and readers, and since when it is contended (the moment the second agent touched it, when one of them had written it).
- For each agent: whether it wrote or only read, its session, workspace, name and transaction, and when it first touched it. For a file, also what it read and wrote, and the pairwise findings (a write-write conflict, or a read-write anti-dependency, and how exactly the lines overlap).
- **Hottest first:** the most writers, then the most readers (each writer counts twice), then the most severe, then the most recent.
- Symbols are found from the lines of each access, in that workspace's copy of the file (Python, TypeScript and JavaScript). A read of a whole file reads every symbol in it. A write without lines counts for the file only.
- `--json`: one entry for each file or symbol (`kind`, `path`, `symbol`, `writers`, `readers`, `since`, `heat`, and for files `findings`). `--exit-code`: exit code 1 if two agents wrote overlapping lines of a file, or the same file in different versions.

The letters show the kind of access: **R** read, **W** write, **P** search, **X** shell command.

`mascc events` prints the repository's event stream, the one a UI or a relay follows ([events.md](events.md)): work begun and ended, what it read and wrote, warnings, readiness, landings and their outcome, one per line in revision order. `--follow` keeps following (from now, or `--since`); `--json` prints one JSON object per line. `--since <rev>` resumes after the revision of the last event you handled.

## Conflicts

```bash
mascc check                    # the open work of this workspace
mascc check --all              # the work of every workspace
mascc check --live             # also compare with the uncommitted work in other workspaces
mascc check --all --warn       # send the findings to the agents, as warnings
mascc check --json             # the reports as JSON
mascc check --format sarif     # the findings as SARIF 2.1.0, for code-scanning tools
```

```
txn #1  wt-a(agent-a)
  snapshot  4106138 → main@8c1c445: 1 concurrent commit
  observed  7 calls · 2 reads · 1 search · 4 writes · 1 Bash call (reads opaque)
  src/app.py:1:1  high  you changed L1 and main changed L1-2 since your snapshot (8c1c445) — first-committer-wins conflict  [ww]
      fix: bring the integration branch into your workspace (git merge --autostash main), resolve the overlapping lines, and commit
  1 blocking finding (landing would be rejected)
```

Each finding has the same shape as a compiler error: `file:line:col  severity  message  [kind]`, and on the next line, how to fix it. The kinds are explained in [concepts.md](concepts.md#findings). `mascc land` prints the findings that block a landing in the same shape. A finding about the whole work, not one file, has the location `.:1:1`. mascc does not know columns, so the column is always 1.

**`mascc check --live`, as an agent reads it.** For this workspace's work, `--live` answers first: its first line is a verdict, then one group per other work, each finding as `path:lines  severity  what  [kind]`. The snapshot, the counters, `opaque` coverage and the `fix:` lines are left out (`--verbose` prints the full report above):

```
Nothing blocks your landing; 2 things from 1 other work.

wt-b (branch b):
  pkg/geo.py:4  low  bob (workspace wt-b, branch b) changed L4 in their uncommitted work, …  [ww]
  pkg/report.py:7-9  medium  …  [stale_read]

Their changes: `mascc diff --from b`. Everything, with fixes: `mascc check --live --verbose`.
```

or, for what landed on the target, `1 thing blocks your landing: src/app.py:1: …`. The exit code says the same as the verdict.

Another work's change that has not landed never blocks your landing (`land` judges what landed; exit 0 for it), but a high-severity overlap with it is something whoever lands second has to resolve, and the verdict says so: `Nothing blocks your landing yet; 1 high-severity thing from 1 other work: whoever of you lands second will have to resolve it.` `mascc status --warnings` opens the same way.

Without `--live`, `mascc check` prints the full report, and each work's block ends with its verdict: `✓ no conflicts under snapshot isolation`, `1 blocking finding (landing would be rejected)`, or `2 findings, none blocking (landing would not be rejected for them)`.

A finding **blocks** when it would stop `mascc land`: by default, a `high` finding (the landing policy decides, see [configuration.md](configuration.md)). `opaque` (coverage) never blocks.

| Exit code | Meaning |
|---|---|
| 0 | no blocking finding |
| 1 | at least one blocking finding |
| 2 | wrong usage, or an internal error |

`--json` (or `--format json`) prints the reports, with `"blocking"`: the number of blocking findings. `--format sarif` prints a SARIF 2.1.0 log: one run, one rule for each kind of finding (with a link to its explanation), and one result for each finding, with its file and line. The level is `error` for `high`, `warning` for `medium`, `note` for `low`, and `none` for `info`; `properties.blocking` says whether the finding blocks.

<a id="other-agents-code"></a>

## Other agents' changes

```bash
mascc diff --uncommitted sales.csv                # inspect a corrected source file before it lands
mascc diff --uncommitted pkg/h0.py:h0             # a function of one file: the changed lines inside it
mascc diff --uncommitted h0                       # a function, class or variable of any file
mascc diff --uncommitted pkg/h0.py                # a file (relative to the current directory): the diff of the file
mascc diff --from wt-alice                        # the files another work changed and has not landed, with lines
mascc diff --uncommitted pkg/h0.py --from alice   # one work's change to a file (by workspace, branch, task or agent)
mascc diff --uncommitted h0 --context 10          # more lines around each change (default 3)
mascc diff --uncommitted h0 --against workspace   # compare with your own copy, not with the integration branch
mascc diff --uncommitted pkg/h0.py --stat         # only the number of lines added and removed
mascc diff --uncommitted pkg/h0.py --name-only    # only the file names
mascc diff --uncommitted h0 --json
```

`mascc diff --uncommitted` shows other agents' changes that have not landed yet (a *read uncommitted*: see [concepts.md](concepts.md#terms)), as a unified diff in git's format. There is one section for each other open work that changes the file or symbol (uncommitted, or committed and not landed). Each section starts with one line: the work's plain name (its workspace, its task or agent, and its branch: no transaction or session ids; `--verbose` adds them), its state, when it last changed, and whether its tests last passed (when mascc saw a test run). Then comes the diff:

```
pkg/h0.py:h0: 1 other work changes it, not landed yet. Diffs against main.

wt-alice (alice, branch alice): uncommitted; changed 12 s ago
h0 (pkg/h0.py, lines 4–5 in their copy): 1 hunk
@@ -4,2 +4,2 @@
-def h0(x):
-    return x + 3
+def h0(x, scale):
+    return (x + 3) * scale
```

- **A file:** the diff of the whole file, in git's format (`diff --git a/… b/…`, `--- a/…`, `+++ b/…`, and `@@` hunks with three lines of context): `git apply` takes it.
- **A symbol:** the changed lines inside it, with three lines of context (`--context <n>` for more), not the whole definition. If the other work added or removed it, the hunks of the file that add or remove it. `path:symbol` names the symbol of one file: a bare name may be another file's symbol, or a branch's name (`main`). Warnings name symbols this way.
- **`--from <work>`:** only that work, named by its workspace, branch, task or agent. Without a path, it lists the work's changed files, each with its changed lines: `pkg/h0.py:4-5,9 (+3 -2)`. This is what `git diff main...<their branch>` or a look inside their worktree would tell, without leaving your workspace.
- **`--against`:** by default (`integration`), their version is compared with the integration branch (`--- a/…` is the integration branch's file). With `--against workspace`, it is compared with the copy in your own workspace; if they are the same, the section says `(no difference from your workspace)`.
- **`--stat`** and **`--name-only`** work as in `git diff`: only the summary (` pkg/h0.py | 4 ++--` and `1 file changed, 2 insertions(+), 2 deletions(-)`), or only the file name, in each section.
- **`--json`:** each peer with its work (and the store's ids), its plain `name`, state, the diff text (`diff`), and its `insertions` and `deletions`.

With no other work changing it, it prints one line: `No other work is changing h0.` It reads the other workspace's file directly and changes nothing there. With no target and no `--from`, or a `--from` that names no work, the error lists the other open works.

**Looking is not depending.** Warnings name the command in their last line ("See their current code: `mascc diff --uncommitted pkg/h0.py:h0`"), and running it is free: mascc records the look as an event (`peeked`, [events.md](events.md)), and nothing more. It makes no dependency on the other work, does not change the order of landings, and you are not warned when that work is dropped. Code you write after a look is checked like any other code: against what lands, and, live, against other works.

**A read of their version is a dependency.** Reading their file inside their workspace (a Read of `../wt-alice/pkg/h0.py`), or the SDK's `read`, is a read of uncommitted data (a *dirty read*: that version has not landed). When the agent then writes code that uses a symbol it read this way, its work **depends** on the other work:
- **Landing waits.** The landing check defers the landing until the other work lands ("waiting for alice (workspace wt-alice, branch alice) to land h0: your code uses their version, which you read"). With `automation.landing: on-done`, the background landing waits by itself. If the other work lands with the same version of `h0`, the landing goes ahead.
- **A later change is reported.** If the other agent changes `h0` again, the agent is warned at once, with the new code: "alice … changed h0 again since mascc showed it to you: they changed it. Your code uses the version mascc showed you (`def h0(x, scale)` …); update it.", then the `Now:`, `Returns:` and `Diff:` lines. If the other work lands a different `h0`, the landing is rejected until the code is updated.
- **An abort is reported.** If the other work is aborted (`mascc abort`), every agent that read its code is warned, naming it (see [Abort](#abort)). If its workspace is removed without `mascc abort`, an agent whose code uses its version gets a high warning: "alice … dropped its change to h0; your code uses the dropped version."
- **No deadlock.** If two works would wait for each other, the second landing is rejected: "a dependency cycle: … Change your code to work with main's h0, then land again".

`mascc check` reports such a dependency as a `dirty_read` finding that names the other work ("your code uses h0 as alice … has it in work that hasn't landed (you read their version)"). Reading alone is not a dirty read: only code that uses what was read.

**A warning counts as a read.** A warning that shows the other agent's code for a symbol (its `Now:`, `Returns:` or `Diff:` lines) gives the agent the code itself. Agents often write their code from these lines. So when mascc delivers such a warning, it records a read of that symbol, marked as coming from a warning (`source: 'warning'`; reads of their version are `'read'`, looks with the command `'command'`). All of the above then applies to that code too: the dependency, the wait, and the "changed again" and "dropped" warnings. When the landing waits because of such a read, it says so: "…which mascc showed you in a warning". (The landing check has its own rules for code built on a warning; where one of them already holds the landing, its message is the one you see.) Two limits:
- Only warnings with code lines count. A warning about lines of a file, without code, does not.
- Seeing the code alone never makes an agent wait. The work depends on the other work only when the agent then writes code that uses the symbol (a name on the lines it adds). An agent that only reads a warning, or never uses that symbol, lands as before.

`warn.uncommitted: false` in the policy turns the command off, removes the sentence from the warnings, and stops warnings from counting as reads. In a sandbox that can't write mascc's store (Codex's `workspace-write`), the command still prints, and the hook records the look from the shell command.

## Landing

```bash
mascc land                       # the work of this workspace
mascc land --all                 # the work of every workspace that is ready, oldest first
mascc land --accept "pytest tests/test_cart.py"   # this check must pass now, and for every later landing
mascc land --dry-run             # validate, build and run checks, but don't land
mascc land --wait                # if the landing is deferred, keep trying
mascc land --force               # skip validation (the checks still run)
```

A landing has four steps:
1. **Validate** the work. No finding of a rule at `"error"` can remain (see [Isolation and rules](configuration.md#isolation-and-rules)).
2. **Build a candidate.** In a temporary workspace, merge the branch into the current integration branch, or rebase it onto it.
3. **Check** the candidate: run `landing.setup`, `landing.checks`, and every check added with `--accept`.
4. **Publish** the candidate in one atomic step: a compare-and-swap on the integration branch. The branch moves to the candidate only if it still points to the commit that step 1 validated.

If the integration branch moved in the meantime (another landing, or someone pushed), mascc does not publish. It starts again from step 1, against the new commit: it validates the work again, builds a new candidate and runs the checks again. A landing never moves the branch on a validation of an older commit. After `--max-attempts` tries (default 3), the landing is rejected: "main kept moving". `--json` lists the commits that each try validated (`validatedAt`).

When a landing is rejected, the message names the lines to fix. mascc also sends the message to the agent.

`mascc land` also lists the findings of rules at `"warn"`, one line each, under the validation line: they don't stop the landing, but you see what they say (`no blocking findings (2 at "warn")`, then the two findings). `--json` gives only their number (`belowThreshold`).

A change to a function can break calls of it that another agent landed after your work started, in files you never read. The landing check then rejects the landing with a `write_skew` finding (direction `outgoing`) that lists those calls: "main has a call of h1 that your change breaks (you changed what h1 returns (now a pair)): pkg/m10.py:14 uses the value h1 returns. Update that call in your work, or keep h1 compatible." Bring main into your workspace, update the calls (or make the change compatible, for example with a default value for a new parameter), and land again. You are usually warned long before: while the other agent writes the calls, and when its work lands (see [concepts.md](concepts.md#calls-are-reads-that-last)). `mascc check` reports the same finding.

To resolve a conflict, rebase the branch onto the integration branch (or merge the integration branch into it), fix the conflict, and land again. After that, mascc checks the lines you write against the new base, so you can use what the other change added. Lines you wrote before the rebase are still checked against the version you wrote them for, and so are changes that land after the rebase.

Sometimes a landing is **deferred** instead of rejected. This happens when:
- its only problem is that it depends on another agent's change that hasn't landed yet; or
- its files are reserved for another task that was rejected many times.

| Exit code | Meaning |
|---|---|
| 0 | landed (or, with `--dry-run`, would land) |
| 1 | rejected |
| 2 | wrong usage, or a setup error |
| 3 | deferred: nothing changed; try again later |
| 4 | partly landed: some checkpoints landed, and the others are held back |

### Prepare

```bash
mascc prepare [--txn <id> | --task <key>] [--target <branch>] [--json]
```

`mascc prepare` is the first step (*prepare*) of a two-phase commit; `mascc land` is the second. It validates the work now, as `mascc check` does.
- If no finding blocks it (no finding that would stop `mascc land`), mascc records the work as **prepared**, with the commit of the integration branch it was validated against: "txn #4 prepared: validated against main@8c1c445". Exit code 0.
- If a finding blocks it, mascc prints the findings (in the same shape as `mascc check`), and the work stays active. Exit code 1.
- Wrong usage, or no open work: exit code 2.

A prepared work is still open. It keeps its write locks, and `mascc check` shows it ("state  prepared against main@8c1c445", and "(main moved since)" when it did). When you land it, `mascc land` says whether the integration branch moved since the prepare: "main has not moved since", or "main moved since (now 3f2a9b0): validated again". The landing always validates the work again against the commit it lands on.

A new write in a prepared work (an edit by the agent) puts it back to **active**. The agent is told: "mascc: txn #4 was prepared (validated against main@8c1c445); this write puts it back to active. Run `mascc prepare` again when the work is ready." A failed `mascc prepare` also puts it back to active.

You don't have to prepare work before you land it. `mascc prepare` is for orchestrators that want to know that a work is ready before they land it.

`--task <key>` prepares the open work of a task, from any directory of the repository: for an orchestrator that runs its
agents in checkouts of its own, attached with `mascc workspace attach` ([host-managed-checkouts.md](host-managed-checkouts.md)).
Its text is short, one line per blocking finding, for the orchestrator to show as it is.

### Abort

```bash
mascc abort [--txn <id> | --task <key>] [--reason <text>] [--redo] [--json]
```

`mascc abort` ends a work without landing it (a *rollback*):
- The work is aborted. The next tool call in that workspace starts a new work.
- Its write locks are released, so other agents can write those files (see [write locks](#warnings-and-write-locks)).
- Its task's reservation is released too (the priority a task gets after repeated rejections, `landing.contention.starvation_after`).
- Warnings about its changes that no agent has seen yet are withdrawn: those changes will never land.
- Each agent that read its unlanded changes (inside its workspace, with the SDK's `read`, or in a warning that showed it; not a look with `mascc diff --uncommitted`) gets a warning that names it: "txn #7, alice (workspace wt-a, branch a), was aborted: its unlanded work will never land. You read its uncommitted changes: h0 (pkg/h0.py). Don't build on it: use the integration branch's version." If the agent's code already uses that version, the warning is high and says so.

**`--redo`**: the task will be done again (for example, an orchestrator retries it from the start). The reservation is kept, so the retry keeps its priority, and agents whose code uses the aborted version wait for the redo to land instead of being rejected. `--release` is still accepted; releasing is now the default.

mascc also sees an abort without this command, when a workspace or its branch is removed.

`--task <key>` aborts the open work of a task and closes its attachment: an orchestrator whose checkout was attached
(`mascc workspace attach`) says so when the work ended without landing. When it landed, the orchestrator says that
with `mascc land --record <commit> --task <key>` ([host-managed-checkouts.md](host-managed-checkouts.md)).

## Other people's branches

When several people work on one repository, each on a branch with their own agents, `mascc branch` lets the branches
hear about each other through the shared remote. The how-to: [several-people.md](several-people.md).

```bash
mascc branch publish           # this branch will land: make it a source and push its summary (refs/mascc/obs/<branch>)
mascc branch private           # not a source: delete its summary from the remote (it still hears the others)
mascc branch fetch             # fetch the other branches' summaries; tell this machine's agents what concerns them
mascc branch check             # can this branch land on main? (also on a git host: no setup needed)
mascc branch show --json       # this branch's summary
mascc setup --pre-push         # keep a source's summary up to date at every `git push`
```

Every branch listens; only a source publishes. A branch is a source when a pull request into main is open (if
`branches.pull_requests` is `gh`), when you ran `mascc branch publish`, or when `branches.publish` names it
(`branches.private` wins over it). A source that has not moved for `branches.dormant_after` (14 days) gives no news.

## Where a work stands: mascc state

Before landing a branch, a coordinator asks the same questions every time: is it behind the target, and by what? would merging the target in be clean? is a landing running, did one fail, and why? who lands it? `mascc state` answers them, from the store, without git commands by hand ([grpc.md](../spec/grpc.md#work-state)):

```bash
mascc state                      # this workspace's work
mascc state --work mascc/feature-x --json   # by branch (or workspace name, task, transaction id)
mascc state --all                # every open work
```

```
#12 alice (alice) in wt-a on a → main
  behind   2 commits by bob (alice): The changes landed in main.
  ahead    1 commit (1 file); uncommitted: README.md
  fits     not clean: src/app.py lines 2-2 (foo)
  landing  not started
  lander   mascc (on-done), else the agent
  as of    revision 41
```

`fits` merges the target into the work in git's object store only (`git merge-tree`, the uncommitted changes included): nothing in the workspace changes. Where it would not fit, it names the file, the lines both sides changed, and the function (in Python, TypeScript and JavaScript) or the heading or key (in Markdown, JSON, YAML, TOML) they are in.

On a machine where mascc is not enabled, or with `--level outer`, the same command answers for a branch of the shared remote from refs and its published summary alone (the git-only mode, [several-people.md](several-people.md)): committed, published work only, and it says what it cannot know (`unknown: ["uncommitted", "fits.uncommitted", "landingAttempts"]`). The SDKs: `m.state()`, and `m.on('state', …)` for each change ([events.md](events.md)).

## Boundaries and automatic landing

Two settings decide how much mascc does on its own. With the defaults, mascc lands committed work when the session that did it ends, and never changes a branch at any other time.

`automation.boundaries` decides which moments count as the end of a piece of work (a *boundary*):

| Value | Boundaries | What mascc does at a boundary |
|---|---|---|
| `manual` | the agent's own commits | checks the committed work (see below) |
| `assisted` (default) | also: the tests passed after the agent changed files, a subagent finished, a task was completed (agent teams) | asks the agent to commit, if it has uncommitted changes; checks the committed work |
| `autonomous` | also: each time the agent ends its turn | commits the uncommitted changes itself, with a `Mascc-Checkpoint:` trailer; checks the committed work |

mascc counts a shell command as "the tests" if it matches a usual test runner (`npm test`, `pytest`, `cargo test`, `go test`, `make check`, …) or one of `landing.checks`. You can replace this list with `automation.green`.

Only the commands a line actually runs count. mascc splits the line into its commands (at `&&`, `;`, `|` and the like) and checks each one from its first word. So `cd x && npm test` counts, but `echo "npm test"`, `git commit -m "fix npm test"` and `grep -rn pytest src/` don't, and neither does a test command inside a heredoc. Before matching, mascc skips `env`, `time` and `VAR=value` at the start of a command. It also looks at the command that `npx` or `npm`/`pnpm`/`yarn` `run`/`exec` runs, and at the script given to `bash -c`. A pattern in `automation.green` must therefore match from the start of a command (`make ci` matches `cd x && make ci`, not `echo make ci`). It doesn't have to match the whole command: add `$` at the end for that.

A finished subagent is a boundary only when it changed files in the workspace where it finished and some of those changes are still uncommitted there. A subagent that worked in a worktree of its own, or committed its work, doesn't ask the session that started it to commit, even if that session has uncommitted changes of its own.

The tests count as passed only when the command has finished and succeeded. Sometimes a test command is still running when mascc sees it: the agent started it in the background, or it ran so long that Claude Code moved it to the background. When such a command finishes later, Claude Code tells the agent with a task notification, not with a hook, so mascc never sees the result. For mascc, that run is not a green point. If you want mascc to see the result, run the tests in the foreground.

mascc sees only the exit status of the whole command line, so the test command must be the last command on the line. `npm run build && npm test` counts. `npm test | tail`, `npm test; echo done` and `npm test || true` do not count, because their status comes from `tail`, `echo` or `true`, not from the tests. A pipe counts only after `set -o pipefail` on the same line, because then the pipe fails when the tests fail. To see whether a line counts, and why, run `mascc test-status "<line>"`.

Codex sends `PostToolUse` even when a shell command fails. Its 0.163.0 Bash hook response can contain stdout alone, without the exit status visible in the agent's command result. For Codex, mascc requires one isolated test command (no chains, pipes, redirects or nested shells), and either an explicit successful status or a complete final node:test TAP summary with zero failures and cancellations. A partial summary or truncated output leaves the result unknown; mascc says so and queues no passing checkpoint. Other stdout-only runner formats remain unknown. A failure status or failing TAP output always prevents a passing checkpoint. Codex payloads select this behavior even if a legacy hook command omitted `--agent codex`.

Use `mascc test-status --agent codex "npm test"` to explain these additional requirements. To replay a result, add `--response <file>` with the hook's `tool_response` JSON or raw stdout; `--response -` reads it from stdin. Without a response, the Codex result is unknown.

`automation.landing` decides what happens to committed work that is not yet on the integration branch:
- **`on-done` (default):** when a session or subagent in a workspace ends, mascc lands the work of that workspace in the background, through the same landing check as `mascc land`. "Ends" means: a turn ends (`Stop`), a subagent finishes (`SubagentStop`), or the session ends (`SessionEnd`). mascc lands only when:
  - everything in the workspace is committed (mascc never lands uncommitted work; it tells you in `mascc status`);
  - no other session is still working in the workspace;
  - the landing check passes. A landing that needs a merge conflict resolved is rejected: mascc never resolves a conflict on its own.

  If the landing is rejected, the agent is told why. The findings also go to the next session that starts in that workspace, and `mascc status` shows them. Before the session ends, each boundary (a commit, for example) checks in the background whether the work would land, as with `manual`.
- **`on-turn`:** as `on-done`, but only when an agent's turn ends (`Stop`) or its session ends; a subagent finishing is not the end of the turn. This is a harness's "merge after every turn". A harness that runs no hooks ends the turn through the SDK (`hook` with a `Stop` payload, or `endTurn()`).
- **`manual`:** mascc checks the work in the background, as a dry run. It tells the agent whether the work would land, and why not, and `mascc status` shows the result. This dry run is not recorded as a rejection. You, or your orchestrator, run `mascc land`. With `automation.lander: harness`, the agent is not told to: the harness gets the event `ready_to_land` instead.
- **`auto`:** mascc lands the work in the background at every boundary (for example, each commit), through the same landing check as `mascc land`. If the landing is deferred, mascc waits. If it is rejected, the agent is told why. `automation.hold` waits a while before landing, so that quick follow-up commits land together. Like `on-done`, it never resolves a merge conflict.

`automation.ready_check` decides how much of the landing check the background dry run (with `manual`, and with `on-done` before the session ends) runs:
- **`validate` (default):** only the validation and the merge (or rebase) onto the integration branch. It does not run `landing.setup`, `landing.checks` or the accumulated checks, because a test suite can take many minutes, and with several agents it would run after every commit of every agent. The message to the agent and `mascc status` say "checks not run". `mascc land` runs the checks.
- **`full`:** the whole landing check, with the checks, like `mascc land --dry-run`.

`mascc land` and the automatic landings (`on-done`, `auto`) always run the whole landing check, whatever this setting is.

mascc only lands committed work from a workspace with no uncommitted changes. It never commits on the integration branch itself. The hooks for turn ends (`Stop`) and completed tasks (`TaskCompleted`) are installed by `mascc setup`; if you set mascc up before they existed, run `mascc setup` again.

## Warnings and write locks

When an agent changes code that another agent's work depends on, the other agent sees a warning in its context on its next tool call:

```
[mascc] 1 warning about parallel work in this repository:
- [high] pkg/h0.py: bob (workspace wt-b, branch agent-b) changed the signature of h0 (added a parameter: y):
  `def h0(x)` → `def h0(x, y)` in their uncommitted work. You call h0 in pkg/m1.py lines 12–18; account for
  their change before integrating. Callers must pass y. [stale_read]
  Now: `def h0(x, y)`
  Diff:
    -def h0(x):
    +def h0(x, y):
  See their current code: `mascc diff --uncommitted pkg/h0.py:h0`
```

A warning about a definition the agent depends on shows the new code: the new signature (`Now:`), the new return statement if it changed (`Returns:`), and a diff of the definition if it is 8 lines or fewer. The last line says how to see the other agent's current code ([`mascc diff --uncommitted`](#other-agents-changes)); `warn.uncommitted: false` leaves it out, and so does an agent that can't run mascc (`warn.commands`, [configuration.md](configuration.md)): the warning carries what it needs without it. The first line of the block says how many warnings follow.

By default (`warn.relevance: auto`), mascc decides by symbols for Python, TypeScript and JavaScript, and by names for
every other text file (see below). By symbols, a warning reaches an agent when another agent:
- changed the signature of a function it read or calls, what that function returns, or what a module imports or
  exports (a rename counts as a change to the old name), or
- changed a function, class or other definition that it is also changing.

A change to the body of a function it only read, or to a definition it never touched, is recorded with severity
`low` but not delivered. When the two agents started from different versions of the file, mascc compares lines
instead. `warn.relevance: lines` always compares lines, as mascc did before.

By names (any other text file, or every file with `warn.relevance: names`), a warning reaches an agent when another
agent changed lines it read or changed (or lines within 3 of them), or when a word of the change (an identifier, a
heading word, a key, a file name) is in a line it wrote, in any file: a renamed heading reaches the agent that links
to it, a renamed configuration key the agent whose code reads it. The warning shows the hunks that concern the agent.
`warn.relevance: symbol` keeps comparing such files by lines.

Every warning about other work also says whose work it is, its state, whether it came after the agent's read or
write, and whether it is in the agent's workspace or blocks its landing (see
[What a warning carries](concepts.md#what-a-warning-carries)). How warnings are delivered (at once, at the next
commit, or only recorded) and a token budget per task are the policy's `signals` ([configuration.md](configuration.md#signals)).

When the other agent's work lands (and mascc doesn't merge it for the agent, `automation.sync: advise`), the agent
gets one warning for that landing, not one per function: "main now has bob's change to h0 (its signature). Bring main
into your workspace … and update your calls." (For Markdown and text files it says "update your links and references",
for settings files "update your uses of those settings".) It names the changed functions the agent was warned about that its own changed lines use
(call, or read the value of), or that it is changing too; a function it only read (for example a caller of h0 that bob
adapted) is not named. With `warn.relevance: lines`, those are summed up in the same line ("(and to 3 other functions
you only read: …)"). If the agent's work uses none of them yet, the warning names the one it was told about first.

An agent is never shown the same warning twice: a warning whose text it was already shown, from the same source (a
live warning shown when it read a function, queued again word for word when it then wrote that file), is marked
superseded and dropped. The finding stays in `mascc check` and in the landing check. Warnings about the agent's own
work (a sync, a checkpoint, its landing's result) are each a new event, and always shown.

The kind of workspace doesn't change what an agent is told. An agent's own copy is read from its directory; another
agent's copy is read through its workspace's kind: a git worktree's directory, or a clone's last published state
. A clone publishes at most once per `workspaces.publish_interval`, so its last writes may not be
published yet; mascc then brings its published copy up to its last recorded write by redoing the recorded edits
(Claude Code's Write, Edit and MultiEdit, Codex's `apply_patch`) and judges by symbols as for a worktree. Only a copy
changed some other way (a shell command) since its last publish is compared by lines.

### When the change lands: mascc brings it into your workspace

When work that concerns an agent lands on the integration branch, mascc brings the branch into the agent's workspace itself (`automation.sync: auto`, the default). It does this at the end of the agent's next tool call (for Claude Code, at the end of the batch of tool calls of one message: `PostToolBatch`), and only when it is safe. Then the warning no longer says "go and merge main"; it says what is now in the workspace and what the agent still has to change:

```
[mascc] 1 warning about parallel work in this repository:
- [high] mascc merged main into this workspace (your uncommitted changes are kept). It brings bob's change to
  pkg/h0.py. Read pkg/h0.py again before you edit it. Your code still uses the old version; update it:
  h0 (pkg/h0.py): changed the signature of h0 (added a parameter: scale): `def h0(x)` → `def h0(x, scale)`.
  Callers must pass scale.
    Now: `def h0(x, scale)`
    Your calls that still use the old version: pkg/m10.py:14
```

**This changes the agent's workspace.** mascc merges the integration branch the way `git merge --autostash` would: a fast-forward, or a merge commit (never one of the agent's own commits). The agent's uncommitted changes stay uncommitted, and staged changes stay staged. mascc doesn't use the stash.

**When.** Only when all of these are true:
- something that landed concerns the work: the agent read or changed a file that changed, and the change matters to it by the rule that warnings use (for example, a function it calls or read changed its signature). A landing that concerns no one's work brings in nothing by itself; it comes along with the next one that does;
- the workspace is not the main checkout, is not on the integration branch, and no other session works in it (a shared checkout);
- no merge, rebase, cherry-pick, revert or bisect is in progress, git isn't running, and no other tool call of the agent is still running in the workspace (a call ends with its result; a call that gets none, such as one `claude -p` denied without asking, ends with its batch or turn, and a Read, Edit, Write, Grep or Glob call without a result stops counting after 30 s);
- the merge is clean, both for the agent's commits and for its uncommitted changes (mascc checks this first, with `git merge-tree`, without touching anything);
- it can be done within the hook's time budget (3 s; a merge usually takes about 0.3 s).

If it has to wait (a tool call or a git operation is in progress, or the time budget ran out), mascc tells the agent at once what changed, with the code, and that it will merge: "main now has bob's change to pkg/h0.py. mascc couldn't merge main into your workspace yet: a Bash call is still running in it; it tries again at the next step, or run `git merge --autostash main`.", followed by the lines above. When it then merges, the warning says only that, and what is still to adapt: "mascc merged main into this workspace, as announced (…). Your code still uses the old version; update it: h0 (pkg/h0.py): your calls that still use the old version: pkg/m10.py:14". The advice of the git hooks about a landing (to merge or rebase) waits for the sync in the same way: dropped if mascc merges (or the agent merged it itself), shown if it doesn't. A warning that announced the merge ("mascc will bring main into your workspace at the next step") is never shown as it is when the merge didn't happen at that step: it then says why and what to run, "mascc couldn't merge main into your workspace: a checkout shared with another session; run `git merge --autostash main`." The reasons: another session works in the checkout, the hook had already used its time (a busy machine; `MASCC_HOOK_SPENT_MS`, default 4000), the merge didn't fit in its time (`MASCC_SYNC_BUDGET_MS`, default 3000), the agent's `MASCC_SYNC` isn't `auto`, a git step failed.

If the merge would conflict, mascc leaves the workspace as it is and gives the old advice instead, with the files: "main now has bob's change to pkg/h0.py. mascc couldn't merge main into your workspace: the merge would conflict (…) in pkg/h0.py; run `git merge --autostash main`, resolve the conflicts, and update your calls." If a step fails halfway, mascc puts the workspace, the index and `HEAD` back exactly as they were and gives the same advice.

**What the warning says.** One short line that names what landed, and who landed it. Then, if the agent's own code uses a changed function, the change, the new signature and return lines, and the agent's own lines that still use the old version (`file:line`, up to three), when mascc can tell: a call with the wrong number of arguments, or of a function that was renamed or removed. For a changed return value, mascc can't tell from the call, so it lists the lines to check. If the agent only read the changed code, the warning shows the new signature. If nothing the agent wrote uses the change, the warning is only the first line: the agent's files changed under it, and it should know that before its next edit. The warning also names the files the agent had read that the merge changed: what it remembers of them is out of date.

**Why after the tool call, and not before it.** Before a tool call (`PreToolUse`), the agent has already decided what the call does: an edit made against the old text of a file would fail, or a whole-file write would undo the merge. After the call (`PostToolUse`), the agent's next decision is made with the new code and the warning in front of it.

A merge by mascc counts the same as a merge by the agent: calls written after it are checked against the new version at landing, and it ends a wait for code the agent built on ([`mascc diff --uncommitted`](#other-agents-changes)). `mascc check` shows how many syncs of a work mascc made (`2 syncs, 1 by mascc`).

`automation.sync: advise` gives the warning with the advice to merge, as before; `off` says only what landed. `MASCC_SYNC=off|advise|auto` in an agent's environment overrides the policy for that agent. Through the SDK, `txn.sync()` does it when your harness asks (see [sdk.md](sdk.md)).

For each path, the policy decides what happens on a conflict:
- **`record`:** only record it.
- **`warn`:** warn the agents (the default).
- **`deny`:** a write lock (lease). Only one agent at a time can write; other agents are refused, and told why.
- **`ask`:** the same lock, but the user decides. Codex can't ask the user, so for Codex this works like `deny`.

## Analysis

```bash
mascc history [--committed] [--txn-policy branch|session|prompt|checkpoint|…] [--compare]
mascc metrics [--json | --csv] [--since 1d]
mascc debug capture on | off | show | shapes   # store complete hook data (off by default, because it contains file contents)
mascc test-status [--json] "<line>"     # does this shell line count as a passing test run? and why
```

- **`mascc history`** builds a dependency graph of the recorded work. It reports anomaly cycles (G0, G1c, G-single, G2) and gives a verdict on the isolation level that the history reached.
- **`mascc metrics`** exports metrics for each transaction.

## The board

The board ([board.md](board.md), [spec/board.md](../spec/board.md)) needs no git repository: `mascc board serve` serves a project's boards, and the other commands are its clients, on the project's socket (`--project`, or `MASCC_BOARD_PROJECT`) or over TLS with `--server` and `--token`. Every command takes `--json`; an error says its code, its reason and what to do next. `mascc board --help` and `mascc task --help` list every option; [spec/cli.md](../spec/cli.md#mascc-board) is the contract.

```bash
mascc board serve --project acme &         # serve the project's boards until stopped
mascc board post dev "the parser is next"  # messages and threads: post, reply, read, threads, wait, tail, inbox, ...
```

### Tasks

A task is a thread whose root says what to do. It is `open` (waiting on its prerequisites, or ready), then claimed, worked on, and settled: `done`, `failed` or `canceled`. A claim is a lease with a fencing token; the holder's writes carry the token, so a holder that stalled past its lease cannot overwrite the next holder's work.

```bash
mascc task create dev "Parse the config" --accept "the tests pass" --accept-command "cargo test"
mascc task create dev "Load the config" --needs <id>      # waits until <id> is done
mascc task plan dev plan.json              # many tasks and their edges in one write, all or nothing
mascc task ready dev                       # what you may claim, oldest first
mascc task list dev --state claimed,active
mascc task get <id> --thread               # the task, every field, and its thread
mascc task depend <b> --on <a>             # b waits on a; `link <from> <to> <type>` for any edge, `unlink` to remove
mascc task assign <id> --owner ada --for "fx via ada" --max-attempts 5
mascc task cancel <id> --reason "not needed"
```

By hand, the holder claims, renews and settles with the token `claim` printed:

```bash
mascc task claim --ready dev               # prints the claim's token
mascc task renew <id> --claim-token <t> --progress "half way" --phase active
mascc task block <id> "Which flag do we keep?" --claim-token <t>   # ask in the thread; the answer unblocks it
mascc task complete <id> "merged in 3f2a1c" --claim-token <t>      # or fail, or release to give it back
```

Most of the time `mascc task run` does all of that around a command:

```bash
mascc task run --ready dev -- ./work.sh
```

It claims the oldest ready task in `dev`, runs `./work.sh` with `MASCC_BOARD_TASK` and `MASCC_BOARD_TASK_TOKEN` set, renews the claim at a third of its lease while the command runs, and settles by the exit code: 0 completes the task; anything else fails it, with the last lines of the output as the result. Inside the command, `mascc task renew --progress "..."` or `mascc task block "question"` need no task and no token: they take them from the environment, and they may run under the agent's own profile (`MASCC_BOARD_PROFILE`) when `run` itself ran without one. With `--wait-ms <n>`, `run --ready` waits up to that long for a ready task (hours, if you like) instead of failing at once. If the claim is lost while the command runs (the owner canceled the task, or the lease ran out), `run` stops the command and exits 124 without settling anything. Its exit status is otherwise the command's; 125 is a board error such as no ready task, so `while mascc task run --ready dev -- ./work.sh; do :; done` works through a channel until a task fails or none is left.

## Other commands

```bash
mascc policy [show | test <path>… | init [--local] | validate]   # see configuration.md
mascc hook        # handles a hook event (JSON on stdin); the installed hooks call it
mascc daemon      # the background runner for automation; the hook starts it (--done: a session ended)
mascc serve       # serves the store on a Unix socket (gRPC); hooks and SDK clients use it while it runs (spec/grpc.md)
mascc sync --once                  # exchange this host's log with the other hosts' through the shared remote (spec/distributed.md)
mascc sync export --out ha.jsonl   # this host's event log as a batch file
mascc sync apply hb.jsonl          # another host's batch, applied to this store
mascc sync remote-id git@github.com:acme/app.git   # the remote identity mascc derives from a URL
mascc sync adopt --force           # a new store continues its host's log on the remote (the old store's unpushed events are lost)
```

You don't normally run `mascc hook` or `mascc daemon` yourself. `mascc serve` is optional: without it, every hook and command works on the store directly. For `mascc policy`, see [configuration.md](configuration.md).
