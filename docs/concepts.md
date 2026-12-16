# stig concepts

stig tracks how agents use files in a Git repository. Your application reports reads, searches and writes through the [SDK](sdk.md) or [hooks](generic-hook.md). stig uses those observations to warn agents about changes and check work before it reaches a shared branch.

For task assignment and decisions, see the [board](board.md). For workspace and landing commands, see the [CLI guide](commands.md).

## Why concurrency control

A writer reads `sales.csv` and drafts a report in `summary.md`. A researcher corrects the sales data in another workspace. Git can merge those files cleanly even though the report may now quote an old figure.

If stig observed the read and the edit, it can flag the changed input. The writer or a check supplied by your application must decide whether the conclusion still holds. The [billing example](../README.md#example-with-coding-agents) shows the same problem when a coding agent changes a function that another agent calls.

- A **workspace** gives an agent its own copy of the files.
- A **transaction** groups the observations and changes for one piece of work.
- A **warning** gives the agent a chance to respond while it works.
- **Landing** checks the candidate against the current integration branch before advancing it.

## Which agents

Any agent whose application can report file accesses can participate. An analysis pipeline can use the [SDK](sdk.md) directly. A runtime that observes tool calls can send [generic hook events](generic-hook.md). Claude Code and Codex have built-in adapters. Agents using different adapters can share one repository and receive warnings about each other’s work. This includes separate sessions, Claude Code subagents using `isolation: worktree` and workspaces created by the Codex app.

## What mascc does

- **Records** observations from hooks and SDKs, including which files and lines each agent read, searched and wrote, and which version of each file it saw.
- **Warns** an agent when another agent changes a file it read or is editing, in the agent's own context, as often as it is worth it. What would waste the agent's work interrupts at its next prompt or tool call: another agent changed lines it is changing, a change breaks code it calls, main changed lines it changed, a function its code uses changed or was removed, mascc's sync conflicts. What it only read waits for a natural break (a commit, a passing test run, the end of its turn), and what is no longer true by then (the other work was dropped, or landed) is only recorded. Several warnings about the same other work come as one message.
- **Shows** another agent's unlanded changes (`mascc diff --uncommitted`, and the `Now:`, `Returns:` and `Diff:` lines of a warning), so an agent can build on it before it lands. mascc remembers what the agent built on, whichever way it saw the code: if the agent then writes code that uses it, its work lands after the other agent's, and it is warned at once, with the new code, if that code changes again or is dropped. Seeing the code alone never makes an agent wait.
- **Brings landed work in.** When work that concerns an agent lands, mascc merges the integration branch into the agent's workspace after its next tool call, if the merge is clean (the agent's uncommitted changes are kept), and tells the agent which of its calls still use the old version. If the merge would conflict, it changes nothing and tells the agent to merge, with the files (see [When the change lands](commands.md#when-the-change-lands-mascc-brings-it-into-your-workspace); `automation.sync`).
- **Validates** a branch against everything that changed since the branch started. It finds edits to the same lines, calls to functions whose signature changed, reads of files that have since changed, searches whose results would now be different, and calls on the integration branch that the branch's change of a function would break.
- **Lands** work through the landing check (`mascc land`). It validates the branch, builds a test merge, runs your checks on it, and then moves your branch forward in one atomic step. If only some commits of a branch have problems, it can land the other commits and hold back the ones with problems.
- **Creates** workspaces for agents from the correct branch. It also takes over workspaces that harnesses create themselves.
- **Works across harnesses.** stig can track agents and subagents separately, including when different applications report their activity to the same store.

Some agents share one checkout, for example two sessions started in the same directory, Claude Code agent teams, or subagents without workspace isolation. These agents are not isolated from each other. mascc tells each session once that another agent works in the same checkout, warns both when they change the same file (they can overwrite each other's edits), and reports the shared checkout as an isolation problem at landing. For full protection, give each agent its own workspace: with `isolation: worktree`, with `workspaces.shared: "steer"` (mascc then gives a second session its own workspace), or with `mascc worktree new`.

An error inside mascc never stops an agent: if a hook fails, the agent continues.

## Integration branch

mascc lands work into the repository's integration branch, usually `main`. `mascc setup` records it: the remote's default branch (`origin/HEAD`), else `main`, else `master`. It never follows the branch your checkout happens to be on: if your main checkout sits on an old branch for a while, agents' work still lands into `main`, `mascc status` says once that the main checkout is elsewhere, and mascc doesn't land the main checkout's own commits by itself.

To have agents land into a feature branch, name it: `target` in the policy (the local policy, for this machine only), `mascc setup --target feature-x`, `mascc worktree new --target feature-x`, or create the agent's branch from it by name (`git worktree add -b agent ../agent feature-x`). You then open the pull request to `main` yourself.

mascc chooses the integration branch of a piece of work in this order:
1. `--target`;
2. the branch that mascc recorded when it created the workspace;
3. `target` in the policy;
4. the branch that the workspace's branch was created from, by name;
5. the branch `mascc setup` recorded;
6. the remote's default branch, else `main`, else `master`;
7. only if the repository has none of these, the branch checked out in the main checkout.

## Work

What one branch does in one workspace, from its snapshot (the point where it left the integration branch) until it lands. mascc follows the work through git:
- *committed*: its commits are on the integration branch;
- *aborted*: its workspace or branch was deleted;
- *synced*: it was rebased onto, or merged with, a newer version of the integration branch, by the agent or by mascc (`automation.sync: auto`). Either way, the work has seen the new version from then on: code written after it is checked against that version.

Each piece of work has an id, shown as `txn #<id>`. The design and the research tools call it a transaction.

## Checkpoint

Each commit that an agent makes on its branch. When some checkpoints of a branch have problems, the others can still land (see `landing.scope` in [configuration.md](configuration.md)).

## Findings

The problems that validation reports. Each finding has a severity (`high`, `medium`, `low` or `info`), and a level from its rule: `error` blocks the landing, `warn` is only shown (see [Isolation and rules](configuration.md#isolation-and-rules)). Each finding id below is also the name of its rule.

| Finding | Meaning |
|---|---|
| `ww` (write-write conflict) | You and another change both edited the same lines. The change that landed first wins. |
| `write_skew` (write skew), `direction: "incoming"` | Your code uses a function, class or constant whose signature another change modified, or your new code uses the value a function returns and another change modified what it returns (for example a number became a dict). Git can merge this without a conflict, but the code is broken. A change of what a function returns counts only when mascc can tell that the shape changed, by the same rule as for callers (see [Calls are reads that last](#calls-are-reads-that-last)), and only for your calls that use the value as it is: a call that already takes the value apart (`h1(x)["value"]`, `h1(x)[0]`, `a, b = h1(x)`) is not counted. If you read or were told about the new version, mascc assumes your code may already be written for it, and counts only calls whose value the new shape can't support: a call used directly in arithmetic or a comparison (`h1(x) + 8`, `h1(x) < 3`) when the function returned a number and now returns a pair, a dict, a list, a string or `None`. A value kept in a name, passed on or returned is not counted then. The landing check reports this one in every `landing.reads` mode, since the read-version check compares signatures only. |
| `stale_read` (stale read) | Code that you read has changed since you read it. To clear it, bring the integration branch in if you haven't, read the file again, and rewrite the lines of your change that use what changed. mascc counts each line you wrote as based on the newest read of the file before you wrote it, so reading the file again does not clear lines you wrote before, even if they are correct. |
| `dirty_read` (dirty read) | Your code uses another agent's version of a function that has not landed yet (a warning showed it to you, or you looked at it with `mascc diff --uncommitted`), not the version the integration branch has. The landing waits for that change instead of failing. Only a use of their version counts: the new name of a rename (a call or an import of it), a call that only their new parameters accept, or a value taken apart (`h2(x)[0]`) that the integration branch's version returns as a number. Code that still uses the integration branch's version, like the old name of a rename or a call that fits its parameters, is not a dirty read. If their change lands later, `write_skew` (both directions) checks those calls. When mascc can't tell which version a use fits (a call with `*args`, a function passed as a value, a method), any use of the name counts. |
| `read_version_mismatch` (read version) | A changed line depends on an interface (for example a function signature) that the integration branch doesn't have, or your interface change breaks code that another agent added. A line counts only if it uses a form the integration branch doesn't have, whatever version you were looking at when you wrote it. If a warning or `mascc diff --uncommitted` showed you another agent's unlanded rename of `h2` to `h2_v2` and you still call `h2.h2(x)`, or you call `area(2, 3)` while their `area` takes a third parameter, the line uses the integration branch's version and passes. A call of the new name, or one that only their new parameters accept, waits for their change to land. The same goes for a version you read that has since changed on the integration branch. When mascc can't tell which version a line fits (a call with `*args`, a function passed as a value, a value taken apart from a changed return), the line counts if the version it was written against differs from the integration branch's. This is what the landing check checks by default (`landing.reads: "read-set"`), in place of `stale_read`, `write_skew` (incoming) and `dirty_read`. `mascc check`, and the landing check in its other modes, report those three instead. |
| `write_skew`, `direction: "outgoing"` | Your change to a function (its parameters, its name, or what it returns) breaks calls of it that are on the integration branch and that you did not update, for example calls another agent added after your work started. The message lists the calls (`file:line`) and says what to do: update them in your work, or keep the function compatible. See [Calls are reads that last](#calls-are-reads-that-last). Turn this direction off with `rules.write_skew: ["error", { "direction": "incoming" }]`. |
| `phantom` (phantom) | A search that you ran (Grep, Glob, `rg`…) would now find different files. |
| `isolation_violation` | Isolation was broken: an agent touched another workspace's files (`violation: "cross_workspace"`), or two agents work in the same workspace (`violation: "shared_workspace"`). The message says how to get back: use your own workspace's copy, or move one agent to its own workspace. |
| `opaque` | mascc couldn't see what a shell command read. Shown as part of the coverage report. |

The signature checks use tree-sitter, for Python, TypeScript/TSX and JavaScript. Other text files are compared by their lines and their names (headings, links, settings keys; see below).

## What a warning carries

A finding blocks a landing; a **warning** only tells an agent, while it works, about another agent's change that concerns it. Five rules shape warnings:

1. **The agent judges; mascc routes and attaches.** mascc does not decide whether the change breaks the agent's work. It sends the right change to the right agent, with enough around it, and the agent decides.
2. **A warning is an envelope plus a diff.** The diff says what changed; the envelope says what a diff cannot (below).
3. **Only what is relevant.** Only the hunks that concern the agent, and only to an agent a change concerns. Reading a warning costs the agent tokens, so a warning to the wrong agent is not free: it hides the right one.
4. **Precision where mascc blocks.** A landing is rejected only for what mascc knows: overlapping lines, code a parser reads, a name the work still uses that the target removed, and the project's own checks. Everything else is a warning.
5. **Parsers are an upgrade.** Python, TypeScript and JavaScript are read by a parser; every other text file is read by its names.

So a warning has three parts:

- **Its text**: what changed and why it may concern this agent ("Your README.md line 5 refers to `#install`", "You call area in src/report.py lines 1–5").
- **The envelope**: whose work it is (agent, user, workspace, branch), why (its task and newest commit message), its state (uncommitted, committed, landed, dropped; still being worked on or not), what mascc knows about the agent's part in it, where it stands (already in the agent's workspace or not; whether the agent's landing would be rejected for it now), and what to do, in plain words ("account for their change before you change README.md line 5 again"; a command to look closer comes after it only where the agent can run mascc). When the change overlaps lines the agent wrote or calls code it changed, the envelope says so strongly, and only what is true: once the change landed, "what you built is stale"; while it has not, it is in another workspace and nothing the agent built on changed, so "Your change to README.md line 5 and theirs will be combined when both land; check they fit together." When mascc only matched a name, it says no more than that: "It may concern you: a name matches, mascc did not check more."
- **The hunks** that concern the agent, with two lines around each, not the whole change, and how to see the rest (`mascc diff --uncommitted <file>`).

For example:

```
- [high] docs/guide.md: bob (workspace wt-b, branch b) changed line 5 in their uncommitted work (removes `#install`; adds `#setup`). Your README.md line 5 refers to `#install`. [stale_read]
  Their work: uncommitted, still being worked on.
  For you: It may concern you: a name matches, mascc did not check more.
  Their change, docs/guide.md @@ -5,1 +5,1 @@:
     Intro.
     
    -## Install
    +## Setup
     
     Run make.
  Do: account for their change before you change README.md line 5 again. See their change: `mascc diff --uncommitted docs/guide.md`.
```

Which agents a change concerns depends on `warn.relevance`: by symbols for code a parser reads, by names for any other text file. **A name** is a word that stands where names stand, never an ordinary word of a sentence: a heading (its anchor, `#install`), a link's target, a key of a settings file (`cache.ttl_seconds`), text in backticks, a file name or path, a flag (`--fast`), or a word shaped like an identifier (`db_host`, `maxFiles`, `h0`). A change concerns an agent when it changed lines the agent read or wrote, or lines near them, or when a line the agent wrote refers to a name the change removed or defines. Two paragraphs that share the word "feature" do not concern each other. The changed names a warning lists start with the ones that matched this agent. When another agent adds a link to a heading, or a use of a key, that your own change removes, you are told too: when both land, that reference breaks.

How warnings are delivered (at once, at a natural break, or only recorded: the three tiers), and how often an agent may be interrupted, is the policy's `signals` section ([configuration.md](configuration.md#signals)). The SDKs have the same parts as fields: `Warning.envelope`, `Warning.hunks`.

**Text files at landing.** For a file without a parser, the landing check follows the same names. A stale read of such a file (you read it, and the target changed it since) blocks only when your own change still refers to a name the target removed or renamed (a link to the old heading, the old key), and you have not brought the change in. After you merge the target, the lines you write rest on what you merged; fixing the old references is enough. Any other stale read of a text file is reported, not blocking. In the other direction, your landing is rejected when it removes or renames a heading or a key that lines the target added since your work started still use ("main has 2 references to `#cache-expiry` that your change breaks: docs/guides/cache-1.md:11, …"). A removed setting or dependency counts only where something reads it (code that imports or looks it up, configuration that names it, documentation that spells its path like `cache.ttl_seconds`), never where prose merely mentions the word.

The read-version check ignores prose, comments and literal text, and follows names in the same file or through imports instead of matching unrelated names across files.

## Terms

mascc uses the usual words of database concurrency control. In mascc, a "database" is the set of files in a repository, and a "transaction" is one agent's work.

- **Transaction:** a group of reads and writes that should act as one unit: either all of it is applied, or none of it. In mascc, a transaction is one piece of work (one branch in one workspace, see [Work](#work)); landing it is the commit.
- **Read set:** everything a transaction read: here, the files, lines and functions an agent read or searched, and the version of each that it saw. `landing.reads: "read-set"` (the default) checks each changed line against the version in the read set that it was written from.
- **Read uncommitted:** reading another transaction's changes before they are committed. `mascc diff --uncommitted` lets an agent do this on purpose: it shows another agent's uncommitted (not yet landed) code, and mascc remembers it.
- **Stale read:** a read of a version that has since changed. The reader may act on outdated information (`stale_read`).
- **Dirty read:** a read of another transaction's uncommitted change. If that change changes again or is thrown away, the reader built on something that never lands (`dirty_read`).
- **Write skew:** two transactions each read something the other one changes, and each change is fine alone, but the two together are wrong. For example, one agent changes what a function returns while another adds new calls that use the old return value (`write_skew`).
- **Phantom:** a search that would now return different results, because another transaction added, removed or renamed files that match it (`phantom`).

**Isolation levels.** An isolation level says which of these anomalies a database lets through. Under *read committed*, a transaction never sees uncommitted changes (no dirty reads), but what it read can change under it: stale reads, write skew and phantoms are all possible. Under *snapshot isolation*, each transaction works on a snapshot taken when it began, and of two transactions that write the same data, only the first to commit succeeds; write skew and phantoms are still possible. *Serializable* lets nothing through: the result is as if the transactions ran one after the other. mascc's `isolation` setting picks one of these three (see [configuration.md](configuration.md#isolation-and-rules)); the default is `serializable`.

## Calls are reads that last

A database checks what a transaction *read* while it ran. Code is different: a call of a function keeps depending on that function after it lands. Each call on the integration branch is a read that lasts. So the work that changes a function must account for every call of it that is on the branch when it lands, also calls that appeared after the work started and that it never read.

An example. Agent A adds new code in `pkg/m10.py` that calls `h1(x)` and uses the number it returns. At the same time, agent B changes `h1` to return a pair, and updates every call it can see. B never opens `pkg/m10.py`. A lands first. Then B lands: git merges both without a conflict, and main is broken. B read nothing that changed, and A's calls were right when A landed, so rules that look only at what the landing work read find nothing. In the benchmark, almost all remaining broken landings with warnings on were of this kind (the *feature-first* pairs).

mascc handles it in three places:
- **While both are unlanded,** B is warned as soon as A writes such a call (or as soon as B changes `h1`, if A's call came first): "A calls h1 in pkg/m10.py:14 (not landed yet) the old way; your change to h1 breaks it unless one of you adapts." A is warned about B's change, as usual.
- **When A lands,** B is warned at once, with the calls on main (`file:line`): update them in your work, or keep `h1` compatible. With `automation.sync: auto`, mascc also merges main into B's workspace, and its message lists the calls to update.
- **When B lands,** the landing check stops it (`write_skew`, outgoing) if main would still have calls of `h1` in the old form.

The other order is write skew: B changes what `h1` returns, updates the calls it can see, and lands first. A's new code still uses `h1(x)` as a number. When A lands, the landing check stops it (`write_skew`): "your change uses the value h1 returns, but main changed what h1 returns (now a dict) in pkg/h1.py". A is told the same as soon as B lands, and with `automation.sync: auto` the sync lists A's call among the calls that still use the old version.

To avoid false rejections, mascc judges each call:
- A rename or a removal: every use of the old name breaks, also an import of it.
- New parameters: only calls that the new parameters don't accept (too few or too many arguments, an unknown keyword). A new parameter with a default value keeps old calls valid. A call with `*args`, `**kwargs` or a spread is not judged.
- What it returns: the shape of the value (a number, a pair, a dict…) or the declared return type. This counts only when mascc can tell that the shape changed: both the old and the new return are plain values (a literal like `(x + 1, 0)` or `{"value": v}`, a number, a string, `None`, or arithmetic on numbers and names like `x + 1`), or both versions declare a return type and it changed. A return that mascc can't read the value of (a call, arithmetic on a call, a name) is unknown, and unknown is not a change. So `return 2 * h1(x) + 9` → `return 2 * h1(x)[0] + 9`, which adapts to a new `h1`, is not a change of what the function returns, and its callers are not flagged. Live warnings can still mention the changed return line, as a lower-severity change to the function. A call can't show whether its code expects the old value, so the landing check counts only calls that B did not write and could not have seen (they appeared on the branch after B's work started), or that mascc listed to B in a warning and B left as they were. A call whose value is not used, or is taken apart (`h1(x)[0]`, `a, b = h1(x)`), is not counted.
- Calls are matched to the function through their imports (`from pkg import h1; h1.h1(x)`, `from pkg.h1 import h1`, `import { h1 } from './h1'`). A function with the same name in another module is never counted.

Every rule that says "your code uses S" (live warnings, `dirty_read`, `write_skew` both ways, `read_version_mismatch`, stale reads, `mascc diff --uncommitted` dependencies, the sync's notes) decides it the same way: a name counts as a use of S only when it resolves to S. That is the same file's own definition, an import of S's module (named, aliased, default, `import * as m` / `import m` then `m.S`, `from . import m`, or a re-export one module away), or a member through `this`/`self`, or through a variable known to be of S's class (`w: WorkImpl`, `new WorkImpl()`). A local, a parameter, a local function, another module's export of the same name, and a string (`spawn('mascc', ['land'])`) never count. Where mascc can't resolve a name (a star import it can't follow, `require` of a variable, a name that nothing in the file binds), it says at most "may use", at low severity, and never blocks a landing. Two works editing the same definition is a write-write overlap, not a dirty read: a dirty read needs the code to use the peer's form (a call only the peer's parameters accept, the new name of a rename) or to copy the peer's lines.
- Methods (`obj.total()`) are not judged: mascc can't tell which class `obj` is.

## How it works inside

- **Capture.** One command, `mascc hook`, handles every hook event of Claude Code and Codex:
  - Before a tool runs (`PreToolUse`), it records the versions of the files the tool will touch. After the tool runs (`PostToolUse`), it records what the tool read, wrote or searched, with line ranges.
  - Codex reads and edits files through shell commands (`sed -n`, `cat`, `rg`, `grep`, `find`, redirections, `sed -i`, …) and `apply_patch`. mascc parses these into the same records.
  - A hook call takes about 30–40 ms. It never makes the agent fail.
- **Storage.** mascc keeps all its data in one SQLite database per repository, which every workspace of the repository shares. Each repository gets one directory, `~/.mascc/repos/<repo>-<id>/`. Set `MASCC_HOME` to use a different place than `~/.mascc`. The directory holds the database, `state.db` (SQLite, in WAL mode), the local policy and an error log, so mascc adds no files to your repository. Paths in the database are relative to the workspace, so `src/app.py` in two workspaces is one file in two versions. Older versions of mascc kept this directory in `<git-common-dir>/mascc`; the next `mascc` command moves it.
- **Sync.** After a tool call, the hook checks (from files, without git) whether the integration branch moved since the work last looked. Only then does it run git: it checks whether what changed concerns the work, and whether the merge is clean, without touching the workspace (`git merge-tree`, on the workspace's own state as a tree). Then it moves the workspace, `HEAD` and the index in three steps, and undoes them all if one fails. It never runs during a tool call, and it gives up if it can't finish within 3 seconds.
- **Validation and landing** run in the `mascc` command line tool (or in your harness, through the SDK) and read git directly. The hooks start git processes only for a sync and for automation at boundaries.
- **SDK.** The crate `mascc-stig-sdk` (crates/stig/sdk) is the public interface. The hooks (crates/stig/hooks) and the commands `check`, `prepare`, `abort` and `land` (crates/cli) are adapters over the same code (crates/stig/check and crates/stig/store).

## The measured result (stig, on code)

Measured on parallel feature work with deliberate conflicts ([the long workload](../bench/README.md#wasted-work-and-time-to-awareness-the-long-workload-2026-11-07), Claude, 3 seeds):

| | without mascc | warnings only | warnings + landing check |
|---|---|---|---|
| agent spending wasted on work that was thrown away | 31% | 15% | 0% |
| the affected agent learned of the change | 27 s after it, from a broken main | 0.35 s after it, before it landed | 1.1 s after it, before it landed |
| agents that adjusted before integrating | 0 of 6 | 4 of 6 | 6 of 6 |
| total cost | $0.76 per run | $0.77 | $0.56 (−27%) |

These results describe this coding workload. The machine was busy, so the timings are indicative. Measure your own workload before using the numbers to estimate savings. A merge queue without mascc also reached 15% waste, but it tells the agent only after the work is finished.

The live benchmark measures wasted agent runs, seconds and dollars, and how long it takes an agent to learn about a conflicting change. It compares the same tasks and seeds with and without warnings; integration safety is measured separately.
