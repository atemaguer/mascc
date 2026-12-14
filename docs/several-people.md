# Several people, each with agents, on one repository

mascc (Multi-agent System Concurrency and Coordination) is a suite of concurrency and coordination tools for multi-agent systems, two independent tools, each usable alone: **stig**, coordination through the shared work, and **the board**, coordination through communication. This page is about stig between people: it is for a team where each person works on their own branch, on their own machine, with several agents, and
everybody pushes to one shared repository (GitHub, GitLab, or a bare repository on a server).

stig works on two levels here:

- **The inner level: one person's agents.** On Alice's machine, her agents work in git worktrees and land into her
  branch, `feature/alice`. This is what mascc does on one machine: warnings in real time, write locks, the landing
  check. Nothing about it changes: only the branch they land into is `feature/alice` instead of `main`.
- **The outer level: the people.** Alice's and Bob's branches meet on the shared remote, and later in `main` (through
  pull requests). Between them, mascc uses **git only**: no server, no token, no shared store. It shares only
  **committed** work. What an agent has not committed yet stays on its machine.

The reference is [spec/cli.md](../spec/cli.md#mascc-branch) (`mascc branch`), [spec/store.md](../spec/store.md) §8 (the
summary's format), [spec/policy.md](../spec/policy.md) (`branches.*`) and [spec/daemon.md](../spec/daemon.md) (the
background fetch).

## 1. What travels between the machines

Each branch has a **summary**: what its commits since it left `main` wrote and read. It lists the files and lines
written and, for Python, TypeScript and JavaScript, the functions and classes whose signature or body changed; for
other text files, the headings and keys removed or renamed. For the work mascc landed into the branch, it also lists
what the agents read. For commits made with plain git (by a person, or on a machine without mascc), it has what the
diff shows, and says that the reads are unknown.

The summary is a small JSON file in a commit, at `refs/mascc/obs/<branch>`. It is pushed to the shared remote next to
the branch. A normal `git clone` does not fetch it. It can always be made again from the branch's history and the
machine's store: the same branch gives the same summary.

## 2. Set up each machine

On each person's machine, in their clone of the shared repository:

```bash
git switch -c feature/alice          # the person's branch
git push -u origin feature/alice
mascc setup --pre-push               # mascc as usual, plus a pre-push hook that keeps the summary up to date
mascc branch publish                 # this branch will land into main: publish its summary
```

`--pre-push` is optional. Without it, run `mascc branch publish` after each `git push` (or let the background fetch
do it, every few minutes).

Agents then work as usual. Their worktrees are made from `feature/alice`, so they land into `feature/alice`:

```bash
git worktree add -b a1 ../wt-a1 feature/alice    # or: mascc worktree new, from the main checkout on feature/alice
```

If the shared branch is not called `main` (or `master`), or the remote is not `origin`, say so in the policy:

```json
{ "version": 1, "branches": { "remote": "origin", "target": "develop" } }
```

## 3. Publish: tell the others what your branch did

Every branch **listens**: it hears what the other branches changed (section 4). A branch **publishes** its summary
only when it is meant to land into `main`. Such a branch is a **source**. A branch is a source when one of these says
so (the first one that has an answer decides):

1. **A pull request into `main` is open**, if you let mascc ask the git host. This is off by default. With
   `"branches": {"pull_requests": "gh"}` in the policy, mascc runs the GitHub CLI (`gh pr list`) with `gh`'s own
   login. mascc has no password or token of its own, and calls no API itself.
2. **You said so**: `mascc branch publish` makes the branch a source; `mascc branch private` makes it not a source.
   mascc keeps your word in this clone's git config (`branch.feature/alice.masccPublish`). It stays with the branch
   when you rename it, goes away when you delete the branch, and is never pushed.
3. **The policy names it**: `branches.publish` and `branches.private` are lists of branch-name patterns. When both
   match, `private` wins.

When nothing says so, the branch only listens. It publishes nothing.

```bash
mascc branch publish        # this branch is a source: its summary is published now, from all its history
git push                    # with the pre-push hook, the summary follows each push
mascc branch show           # what the summary says now (--json: the file itself)
mascc branch private        # not a source any more: its summary is deleted from the remote
```

A team can write the rule once, in the committed policy (`.mascc/policy.json`):

```json
{ "version": 1, "branches": { "publish": ["feature/*"], "private": ["spike/*", "exp/*"] } }
```

Only commits on the branch are published. Work that an agent has not landed into the branch, and work that is not
committed, is never published.

### Experiments

Try an idea on a branch that only listens: `spike/cache`, or any branch nobody marked. Your agents still hear what the
other branches change, but nobody hears about your experiment. That keeps the others' warnings about real work only.

When the experiment turns out well and you want it in `main`, make it a source:

```bash
mascc branch publish        # or rename it to a feature/* branch, or open its pull request
```

Its summary is built at once from the whole branch, so the others hear about everything it changed, not only what
comes next. If you give up on a branch that was a source, run `mascc branch private` (or delete the branch and its
summary goes quiet, see "dormant" below).

The cost: an experiment that lands without being published gave nobody an early warning. The check before it lands
(section 5) still finds what it would break.

## 4. Fetch: hear what the other branches did

```bash
mascc branch fetch
```

This fetches the other branches and their summaries, and compares them with this machine's work: the branch itself,
and every agent's open work. When another branch changed something that one of your agents reads or uses, that agent
is told at its next step, and only that agent. For example, Bob's agent, whose new code calls `h0`, sees:

```
- [high] lib/h.py: Branch feature/alice (Alice) changed the signature of `h0`: `def h0(x)` → `def h0(x, y)` (committed on feature/alice, not on main). You read lib/h.py lines 1–9; your lib/m10.py line 6 calls `h0`.
  Their work: user Alice; last commit "h0 takes y"; committed on feature/alice, not on main.
  For you: Your change to lib/m10.py line 6 and theirs will be combined when both land; check they fit together.
  Do: see it with `git fetch origin feature/alice` and `git show 05ce89aab89b -- lib/h.py`; it reaches you when it lands on main.
```

The agent can then decide: adapt now, or wait until Alice's branch lands on `main`.

You don't have to run `mascc branch fetch` yourself. Once it (or `publish`, or `private`) ran once on a machine, mascc fetches in
the background while agents work, every 5 minutes at most (`branches.fetch_interval`; `"off"` stops it). The hooks
never wait for the network: the fetch runs in a separate process.

Each fetch also publishes the summary of this machine's sources when the remote has new commits of them, and deletes
the summaries of branches the policy or you made private.

**Dormant sources.** A source whose summary has not moved for two weeks (`branches.dormant_after`, `"14d"`; `"off"`:
never) is **dormant**: its old changes are probably not going anywhere soon, so mascc gives no news from it. When its
owner pushes again, its summary moves and it is active again: its news, old and new, arrives at the next fetch.

People see the same news in `mascc status`, in the section **Other branches**: whether this machine's branch is a
source and why, then each other branch with its author, whether it is **active** or **dormant**, whether it landed on
`main`, and which of its changes concern this machine's branch or agents. Branches with no summary (they only listen,
or are private) are listed last as **not shown**.

## 5. The check before a branch lands on main

Before a branch is merged into `main`, check it:

```bash
mascc branch check                 # this branch against main (as the remote has it)
mascc branch check feature/bob     # another branch
```

It compares what `main` got since the branch left it with what the branch changed:

- files that git can't merge (blocks);
- lines of the branch that use a function `main` changed or removed meanwhile (blocks), and lines `main` added that
  use a function the branch changes (blocks);
- lines the branch's agents read that `main` changed since (a warning, it does not block).

Each finding says who changed it on `main`: the branch that landed it (from its summary) and its author. When the check
fails, merge `main` into the branch, fix what it lists, and push again:

```bash
git fetch origin && git merge origin/main
# fix the call
git commit -am "follow h0's new signature" && git push
mascc branch check                 # ✓ no blocking findings
```

Exit code: 0 the branch can land, 1 a finding blocks, 2 an error.

## 6. The check on the git host

`mascc branch check` needs no `mascc setup` and no store: it reads git only. So the git host can run it, and nobody can
skip it:

- **GitHub Actions** (or any CI): [examples/github-branch-check.yml](examples/github-branch-check.yml) checks a pull
  request's branch against its base. Make it a required status check of `main`.
- **A server with plain git**: [scripts/pre-receive-branch-check.sh](../scripts/pre-receive-branch-check.sh) is a
  pre-receive hook. It refuses a push that merges into `main` a branch the check rejects.

Both are examples: adapt them, and try them on a copy of your repository first.

## 7. Limits

- News is as fresh as the last push and fetch: minutes, not milliseconds. That is enough for tasks that take hours.
  Agents on one machine still warn each other in real time (the inner level).
- Only the sources are seen. A branch that only listens, or is private, warns nobody before it lands (the check before
  the landing still runs).
- Only committed and pushed work is seen. Two people who change the same function without committing will not hear
  about each other until one of them pushes.
- Everyone who can fetch the repository can read every summary (file names, line numbers, function names, commit
  messages: no code besides signatures).
- The check judges what `main` got since the branch's merge base. After the branch merges `main`, the merged code is
  judged by your tests and the inner landing check, as for any other change.
- The check matches uses by name. A branch that already adapted its calls to main's new signature, without merging
  main, is still blocked until it merges main (which is what the check asks for anyway).
- The order in a warning ("came after your write") compares the other branch's commit time with your agent's calls:
  it trusts the machines' clocks, to the second.
- One machine, many people in one sandbox (a shared workspace with a live view), or a team that needs privacy between
  users: use one coordinator instead ([several-machines.md](several-machines.md)).
