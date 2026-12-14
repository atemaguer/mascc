# The stig benchmark: wasted work and early awareness

mascc (Multi-agent System Concurrency and Coordination) is a suite of concurrency and coordination tools for multi-agent systems. This bench measures stig, its tool for coordination through the shared work, on code: stig tells an agent when another agent changes code its work depends on, while there is still time to adjust. The benchmark asks whether those early warnings reduce work that must be thrown away or done again: agent runs, seconds, dollars, and the share of total spending. It also measures how long each affected agent takes to learn about the change. The landing check is a backstop; its safety results come after these measures.

The [live long workload](#wasted-work-and-time-to-awareness-the-long-workload-2026-11-07) runs real agents on feature tasks with known conflicting changes. `warn` (warnings, then plain git integration) is the primary mascc condition, paired over the same seeds against `none` (no mascc). The default short workload cannot show the value of avoiding wasted work through early awareness: its edits are nearly finished when a warning can arrive. A merge queue (`none+ci`) is a [later reference comparison](#live-agents-without-mascc-the-controls-and-efficiency-metrics-2026-11-06).

This directory also contains deterministic replay with simulated agents (Experiment A), described first below. Replay uses no LLM or tokens; the same seed gives the same workload and schedule. It measures useful throughput and integration safety, but cannot show whether a real agent changes course after a warning.

The bench is the `mascc-bench` binary (crates/bench). Build it, and the `mascc` it runs, with
`cargo build --release -j 4 -p mascc-bench -p mascc-cli`. Its subcommands: `sim` (replay with simulated agents), `live`
(real agents), `report` (a report from saved runs), `trace record | scripted | replay | shim` (the golden traces of the
conformance suite) and `land-speed` (how long a landing check takes). The commands below are run from the checkout.
(Results dated before 2026-11-22 were made with an earlier harness with the same options.)

```bash
target/release/mascc-bench sim --skew 0,0.8,1.5 --repeat 2                       # all conditions, ~5 min
target/release/mascc-bench sim --skew 0,0.8,1.5 --repeat 2 --recovery redo,rebase,repair   # the recovery sweep, ~25 min
target/release/mascc-bench sim --tasks 8 --agents 4 --skew 1.5 --seed 4 --conditions baseline,check --recovery repair --keep
target/release/mascc-bench sim --from bench/results/<run>/runs.json --recovery-cost 0.5   # re-project saved runs
target/release/mascc-bench sim --long-lived --land-every 2 --session-every 3 --tasks 12 --agents 3   # long-lived agents (below)
```

**Workspace kinds (`--workspaces`).** `sim --workspaces worktree|clone|mixed|sandbox` puts the agents in git worktrees (the default, as before), in clones of the run's shared remote (`mascc workspace new --kind clone`: news through work-in-progress refs, landing by push), in both, a clone first, or each in a simulated sandbox behind one gateway (`sandbox`: the run starts `mascc serve --listen` with TLS and `mascc gateway`; each sandbox has its own HOME and state directory and reaches git and mascc only through its socket; after each hook the sim runs `mascc workspace publish` there, so a run does not depend on timing; not with `--trace` or `--delay`). `live --workspaces` takes `git` (or `worktree`: plain `git worktree add`, the default), `mascc` (`mascc worktree new`), `clone`, `mixed` (clones and `mascc worktree new` in turn) and `sandbox` (as in sim; the agent keeps its HOME, for its login, and gets the sandbox's state directory and the remote helper on its PATH). A no-mascc control can't have clones. In `sim` the clones publish at every write, from the hook itself (`MASCC_TEST_PUBLISH_INTERVAL_MS=0`), so a run doesn't depend on timing (and its hook times include the pushes); `live` keeps the policy's 1 s, so its clones publish through their background processes, as in production.

**Probes and the agents' workspaces (`live`).** A clone keeps its own refs, HEAD and objects; a worktree shares the main checkout's. So the harness never reads an agent's workspace from the main checkout: it pins what a probe needs in the main checkout when it happens (a branch tip is taken from the workspace's HEAD, fetched from the clone when the main checkout lacks the commit, as `refs/probes/<n>/tip` and `refs/probes/first/<task>`), a plain-git integration (no gate, or the merge queue) first takes a clone's branch in (`mascc workspace publish` there, then a fetch of the branch), and clones are removed with `mascc workspace remove`. A probe whose ref is missing is recorded as unknown (`"unknown": true`, `wouldPass` null, and a log line), and the run goes on. A test runs a rejection probe (`check`) and an adaptation probe (`warn+check`, `warn`) in `mascc`, `clone` and `mixed` workspaces and requires the same outcomes. Each run records its kind (`workspaces` in runs.json), the report's metadata names it, and the tables get a `workspaces` column when a run was not in worktrees.

Each run writes `results.csv`, `runs.json` (per run) and `report.md` under `bench/results/<timestamp>/`. That directory is gitignored: results are produced by running the bench, and no runs are stored in the repository. The numbers in this document come from runs made during development; running the bench with the settings each section gives produces them again (runs with live agents vary from run to run).


## Headline results

The measurements that used to open the repository README (moved here 2026-12-03).

Measured on parallel feature work with deliberate conflicts ([the long workload](#wasted-work-and-time-to-awareness-the-long-workload-2026-11-07)): 3 feature agents and 2 agents that change a helper the features call, 3 seeds per setting, quiet machine. "Without" is the same agents with no mascc; "with" is mascc's warnings only, no landing check.

| | Claude (Haiku) without → with | Codex (GPT-6.1 Terra) without → with | Codex (GPT-6 Luna) without → with |
|---|---|---|---|
| agent time wasted on work that was thrown away | 32% → 0% | 34% → 0% | 34% → 0% |
| the affected agent learned of the change | 28 s → 0.8 s after it | 26 s → 8.8 s after it | 25 s → 0.6 s after it |
| agents that adjusted before integrating | 0 → 6 of 6 | 0 → 5 of 6 | 0 → 5 of 6 |
| landings that broke main | 6 → 0 | 6 → 1 | 6 → 1 |
| time until every task was correctly on main | 92 s → 71 s | 75 s → 48 s | 77 s → 83 s |

Without mascc, an agent learns about the change only when its own work breaks main, and it starts again. With warnings, it learns within seconds, while the change is still uncommitted, and builds on the new code. Warnings with the landing check (the default) landed every task correctly for both agents, with no broken landings. Codex agents learn later than Claude agents on Terra only because they call tools less often: a warning arrives with the next tool call. Runs: Claude on 2026-11-07, Codex Terra and Luna on 2026-11-08; the controls without mascc for Terra and Luna on 2026-11-07.

mascc also brings the change into the agent's workspace itself, when the merge is clean, and then tells the agent which of its calls still use the old version (`automation.sync: auto`, the default). Compared with warnings that ask the agent to merge, both with the landing check:

| | Claude (Haiku) agent merges → mascc merges | Codex (GPT-6.1 Terra) agent merges → mascc merges |
|---|---|---|
| time from the landing to the agent's fix | 7.9 s → 6.9 s | 11.0 s → 6.8 s |
| agent time wasted | 18% → 0% | 0% → 0% |
| landings that broke main | 0 → 0 | 0 → 0 |
| time until every task was correctly on main | 51 s → 40 s | 53 s → 50 s |

Runs of 2026-11-13, Claude and Codex Terra. Medians over 3 seeds, so small differences are not significant.

## What's simulated

**Repo** (`workload.rs`):
- A seeded Python package, `pkg/m0..m{M-1}.py`, with K functions per module. Calls only go to higher modules, so the call graph is a DAG.
- A generated test per function that calls it **with its declared arity**.
- `run_tests.py`, a dependency-free runner. This is the **visible suite**: the agents, the merge queue and the landing check's checks run it.
- **The ground truth is a hidden oracle suite** that passes on main. The harness keeps it in the run directory, outside the repository and every workspace. It calls every function in `pkg/` (the generated ones and any an agent added) with its declared arity, as the full visible suite does. With the default settings, it gives the same results as the visible suite (checked on 34 replay runs). Two settings make the visible suite weaker; see "Workload settings" under "Fair comparison".

**Tasks:**
- Each task targets a function chosen by Zipf(`--skew`). Rank 0, the hottest, sits in the last module, so every module can call it.
- There are three kinds:
  - `signature`: add a required parameter, then update the callers this agent's snapshot can find via Grep.
  - `caller`: add a new function in a lower module that calls the target.
  - `body`: change a constant.
- A `signature` change and a concurrent `caller` of the same function are a **write skew**: disjoint files, a clean merge, and a broken suite.

**Agents** (`sim.rs`):
- Each task runs in its own git worktree, so its snapshot is fixed. Every step goes through the **real `mascc hook`**, with payload shapes recorded from Claude Code.
- Tasks interleave on a seeded schedule, with up to `--agents` running at once.
- **Warnings:** with `--reaction adapt`, an agent learns signature changes from them.
- **Denies:** a denied agent waits for the lease, so the scheduler runs others, then retries.
- A finished task commits and is integrated immediately, the way its condition prescribes. Integrations that break main are counted and reverted, so later ones are measured independently.
- **Recovery** (`--recovery`): a failed integration (a landing-check rejection, or a textual conflict in *any* condition, baseline included) is recovered with the run's strategy, at most `--max-recoveries` (default 2) times per task, then the task is given up:
  - `redo`: start over in a fresh workspace from the current main, discarding the work.
  - `rebase`: `git rebase main` in the same workspace, keeping the work, and integrate again. A rebase conflict isn't resolved; the recovery falls back to a redo.
  - `repair`: rebase, resolving add/add conflicts by keeping both sides (other conflicts fall back to a redo). Then, for every function the rejection names, read its current signature and update every call with too few arguments, and integrate again. The functions come from the blocking findings' symbols with a signature facet (`write_skew`, or a `stale_read` of a signature), or from arity errors in failed check output (`ci`). Baseline and warn get no findings from `git merge`, so their repair only rebases and resolves.
  - Recoveries run as scheduled steps of the same agent, so other agents keep landing meanwhile and main can move again before the re-land.

| Condition | Live warnings | Integration |
|---|---|---|
| `baseline` | — (record only) | `git merge` |
| `warn` | ✓ | `git merge` |
| `check` | — | `mascc land`, SI validation (`reject_on: high`) |
| `ci` | — | `mascc land` as a plain CI merge queue: no SI validation, `landing.checks = run_tests.py` |
| `warn+check` | ✓ | as `check` |
| `leases` | — | as `check`, plus a deny lease on the hot module |

**Metrics:**
- `correct`: integrations after which main is green.
- `broken`: integrated, but the suite fails.
- `conflicts` / `rejections`: textual-conflict and landing-check rejection events, including ones later recovered.
- `rejected`: tasks given up after all recoveries.
- `subsumed`: tasks whose rebased change was already on main (an identical concurrent change landed first, so git dropped the commit). Not counted as correct.
- `redos` / `inPlace` / `degraded`: recoveries by redo, by rebase or repair, and rebases/repairs that fell back to a redo.
- `work`: agent work in task units: each task 1, each redo 1, each rebase or repair `--recovery-cost` (default 0.2), and a degraded one both.
- `usefulPerSec`: `correct` per wall-clock second.
- `projectedPerHour`: correct integrations per hour if each task took `--task-seconds` (default 300) of agent time, with `work` shared evenly across agents (steady state) and integration serialized. Replay's own "work" takes milliseconds, so raw wall time over-weights integration overhead.
- `batchPerHour`: the same for this 8-task batch alone, list-scheduling each task's chain of attempts onto one agent. It's coarse: with 8 tasks on 4 agents, one redo can add a whole round. The 2026-10-20 reference run's `projectedPerHour` was this kind of round-based number (`ceil((tasks + retries) / agents)` rounds), which is part of why its gate cost looked like 15–30%.
- `committedSerializableRate`: from `mascc history --committed --granularity range`.

## Reference results (2026-10-20)

*Rerun on the current harness after the checker fixes in "Gaps the harness found". Baseline now redoes a conflicted merge instead of dropping it, every strategy gets up to 2 recoveries, and recovery is `redo`. The original run, where baseline dropped conflicted tasks, overstated the landing check's correctness advantage.*

The settings: 8 tasks, 4 agents, 4×4 functions, `p_signature` 0.3, `p_caller` 0.4, seeds 1–2, reaction `adapt`.

| condition | skew | correct /8 | broken | conflicts | rejections | redos | warnings | projected/h | committed serializable |
|---|---|---|---|---|---|---|---|---|---|
| baseline | 0 | 8 | 0 | 1 | 0 | 1 | 0 | 43.1 | — |
| check | 0 | 7.5 | 0 | 0 | 2 | 2 | 0 | 36.3 | 1.0 |
| ci | 0 | 8 | 0 | 1 | 0 | 1 | 0 | 42.8 | 0.5 |
| warn+check | 0 | 7.5 | 0 | 0 | 2 | 2 | 30.5 | 36.1 | 1.0 |
| baseline | 0.8 | 7.5 | 0 | 4 | 0 | 3.5 | 0 | 32.1 | — |
| check | 0.8 | 7.5 | 0 | 1.5 | 2.5 | 3.5 | 0 | 31.8 | 1.0 |
| ci | 0.8 | 7.5 | 0 | 4 | 0 | 3.5 | 0 | 31.7 | 1.0 |
| warn+check | 0.8 | 7.5 | 0 | 1.5 | 2.5 | 3.5 | 33 | 31.6 | 1.0 |
| baseline | 1.5 | 8 | 0 | 2 | 0 | 2 | 0 | 38.7 | — |
| check | 1.5 | 7.5 | 0 | 0 | 4 | 3.5 | 0 | 30.9 | 0.5 |
| ci | 1.5 | 8 | 0 | 2 | 0 | 2 | 0 | 38.3 | 0.5 |
| warn+check | 1.5 | 7.5 | 0 | 0 | 4 | 3.5 | 54 | 30.8 | 0.5 |

The full table, with `warn` and `leases`, is in `report.md`. A targeted seed (`--seed 4 --skew 1.5`) reproduces a broken baseline integration, an actual write skew, which the landing check rejects and then lands correctly on retry. That case is a regression test in crates/bench/tests/sim.rs (`ground_truth_baseline_breaks_main_on_a_write_skew_seed_and_the_si_gate_does_not`).

## What it shows

**1. Correctness: the condition with the landing check never broke main, and their committed histories never fell below snapshot isolation.**
- In every run, `check`, `ci`, `warn+check` and `leases` had zero broken integrations.
- **History verdicts.** Across both sweeps (144 runs), every committed history under the SI-validating conditions (`check`, `warn+check`, `leases`) is serializable (60) or snapshot isolation (12). None is below SI.
- **Where the SI-only verdicts come from.** They're G2 write skew: an agent read a whole module while another edited lines it didn't touch, which the landing check admits as a low-severity stale read.
- **`ci` is different:** a merge queue that runs tests but doesn't validate SI. It has 6 of 24 committed histories genuinely below SI (G-single), where concurrent edits merged cleanly and passed the tests while violating first-committer-wins.
- **Correction:** an earlier version of this README said every committed history was *serializable*. That was wrong. It was generalized from one seed; the actual figure was 21 of 24 "below SI". Investigating showed four artifacts in the history checker, all now fixed (see "Gaps the harness found"). What the landing check guarantees is snapshot isolation, not serializability.
- **Against a fair baseline that redoes its conflicted merges,** correct counts are about the same (7.5–8 of 8). The landing check's advantage is that it never lets a break through, while without the landing check in-place recovery did once (recovery sweep).

**2. Throughput depends on how failures are recovered.**
- A rejection here is recovered by **redoing the whole task from scratch**. With 5-minute tasks, that costs `check` 16% (skew 0), 1% (skew 0.8) and 20% (skew 1.5) projected throughput against a baseline that also redoes its conflicted merges.
- The result supported the position that the win depends on **cheaper recovery**: rebase or repair instead of redo, as CoAgent and STALE-bench's notification-based recovery suggest. The recovery experiment below measures it.

**3. Live warnings had no measurable effect in replay.**
- 25–57 warnings were delivered per run.
- Simulated agents can only react in scripted ways, and here outcomes were decided at integration.
- This is the main thing replay can't capture: whether a *real* agent changes course. That needs Experiment B, below.

**4. `ci` matched or beat `check`, because these tests are perfect and nearly free.**
- Every function has an arity test, and the suite runs in about 50 ms.
- SI validation pays off when tests are incomplete, slow, or absent for the interaction, and replay doesn't model that.
- So the honest claim for the landing check is that it's cheaper and explains *why* a change is rejected (write skew on `foo`), not that it's more correct than a perfect CI.

**5. The harness found two real mascc bugs, both now fixed and covered by regression tests.**
- **Reverse write skew went undetected:** I change a signature while a concurrent change adds a caller my snapshot never had (crates/conformance/tests/write_skew.rs).
- **Abandoned transactions held write leases:** a rejected task's removed workspace kept its lease, which locked out its own retry.

## Recovery experiment (2026-10-20)

The question: with cheaper recovery than redo, does the landing check keep its correctness without the throughput loss, and at what contention does it pay off?

The setup matches the reference run, swept over `--recovery redo,rebase,repair`: 6 conditions × skew 0/0.8/1.5 × seeds 1–2 × 3 strategies, 108 runs in 20 minutes. Defaults: recovery cost 0.2 of a task, 2 recoveries per task. **Baseline is now fair**: a conflicted merge is recovered with the same strategy as a landing-check rejection, instead of being lost. The runs used mascc at ac0afa1; the later Codex commit changes no code path these simulated tool calls exercise.

Projected correct integrations per hour (steady state). Correct out of 8 is in parentheses, and the change is against the fair `baseline`+`redo` at the same skew:

| condition | recovery | skew 0 | skew 0.8 | skew 1.5 |
|---|---|---|---|---|
| baseline | redo | 43.1 (8) | 32.1 (7.5) | 38.7 (8) |
| baseline | repair | 42.4 (8) −2% | 31.0 (7, **0.5 broken**) −4% | 37.3 (6.5) −4% |
| ci | redo | 42.7 (8) −1% | 31.7 (7.5) −1% | 38.3 (8) −1% |
| ci | repair | 42.0 (8) −3% | 32.7 (7.5) +2% | 36.9 (6.5) −5% |
| check | redo | 36.2 (7.5) −16% | 31.8 (7.5) −1% | 30.9 (7.5) −20% |
| check | rebase | 35.9 (7) −17% | 31.2 (7.5) −3% | 34.0 (6.5) −12% |
| check | repair | 37.6 (7) −13% | 33.1 (7.5) +3% | 35.8 (6.5) −8% |
| check | repair, subsumed counted as done | 42.9 −0.5% | 33.1 +3% | 44.0 +14% |

`warn+check` and `leases` track `check` within 1–2%, and `warn` tracks `baseline`. The full table, with event counts, is in `report.md`. Re-project the saved runs under other costs with `--from runs.json --recovery-cost <c>`.

### What it shows

**1. Correctness holds under every strategy.**
- In 72 runs with the landing check, `check`, `ci`, `warn+check` and `leases` had **zero broken integrations**, with blind `rebase` included.
- This wasn't guaranteed. A rebase moves the transaction's base past the concurrent change, so after a refresh the write-skew check (mascc-stig-check `si`) no longer compares against it. Here every rebased branch was either rejected again, often because main moved once more before the re-land, or landed green. I haven't traced which safeguard caught each one, so a targeted test of rebase after write skew is still open.

**2. Cheap recovery is safe only behind validation.**
- In-place recovery without a landing check *created* a broken integration: `baseline`+`repair` at skew 0.8, seed 1.
- What happened: a conflicted caller was rebased and its add/add conflict resolved, but nothing told it that the callee's signature had changed underneath. It merged cleanly and broke main.
- A redo would have re-read the new signature by accident.
- This is the clearest result of the experiment. Keeping an agent's work across a conflict needs the landing check's findings, both to stay correct and to tell `repair` what to fix.

**3. Throughput: cheaper recovery cuts the landing check's cost, but doesn't remove it against a fair baseline.**
- Counted strictly, `check`+`repair` recovers about half of `redo`'s loss at skew 1.5 (−20% → −8%) and a quarter at skew 0 (−16% → −13%). It's slightly ahead at skew 0.8 (+3%, within the noise of two seeds).
- `rebase` sits between the two: it saves agent time, but more of its recoveries hit a conflict they can't resolve and fall back to a redo (`degraded`: 9 versus 6 for `repair`).
- The strict count penalizes in-place recovery for a workload artifact, `subsumed` tasks (1.5 per run at skew 1.5):
  - At high skew, several tasks make the *identical* change ("add `p1` to `f3_3`").
  - When a duplicate is rebased onto a main that already has it, git drops it as already applied. A redo instead adds `p2`, a new change that counts as correct.
  - Counting those duplicates as done (the task's goal is on main), `check`+`repair` **matches the fair baseline at low contention and beats it by 14% at skew 1.5**.
  - The truth for real tasks lies between the two rows. Real duplicate work is rarer than in this workload, but a real agent would also stop when it finds its change already on main.
- Recovery cost matters less than the number of failures. At recovery cost 0, `check`+`repair` still trails `baseline`+`repair` at skew 0 and 1.5.
  - The reason is that the landing check fails more integrations: 16–20 rejection and conflict events per 6 runs, against 13–14 merge conflicts for baseline.
  - Many of them are rejections that ground truth didn't require. Fair baseline with `redo` broke main 0 times on seeds 1–2, yet the landing check raised 9 `write_skew`, 5 `ww` and 3 high `stale_read` rejections there.
  - The skews do exist (seed 4 reproduces one). But most rejections here guard against a break that a later redo or rebase would have avoided anyway.

**4. When does the landing check pay off? Answer: when a failed integration is expensive and the alternative isn't a perfect test suite.**
- Against a fair baseline with the same recovery, the break-even recovery cost (the highest cost at which the landing check is still at least as fast) is:
  - **never** at skew 0 and 1.5
  - **any cost** at skew 0.8, where baseline+repair broke main and the landing check didn't
- So on throughput alone, the landing check wins exactly where the alternative ships a break, which in replay is the high-contention seeds with real write skews.
- With subsumed tasks counted as done, check+repair beats fair baseline+redo at skew ≥ 0.8 (+3%, +14%) and ties it at skew 0.
- `ci`+`repair` is as correct, and 1–5% faster than `check`+`repair`, for the reason in finding #4 of the reference run: these tests are perfect and nearly free. `repair` works for `ci` too, since it reads the failing function from the test's arity error.

**5. Gaps the harness found, now fixed**:
- **Calls during a rebase were mis-attributed.**
  - Tool calls made while a rebase was in progress (detached HEAD) went to a separate detached-HEAD transaction, so the branch's next `land` was refused.
  - mascc's git info (`gitinfo`) now reads `rebase-merge/head-name` and `rebase-apply/head-name`.
- **The history checker disagreed with the landing check.** It reported 55 of 72 committed histories with the landing check below SI. Four checker artifacts caused this:
  1. Claude's `Write` was recorded as a whole-file overwrite. It's now diffed against its pre-image.
  2. Pure insertions were recorded as replacing a line. They're now the empty range `[p, p-1]`, git's convention.
  3. Version identity was taken from content hashes alone. Two tasks making the identical edit, or content recurring (ABA), produced impossible `wr` edges and false `rw` edges. Edges now also require visibility under SI over workspaces.
  4. Appends made against different file versions were treated as overlapping overwrites. Insertions now never form `ww` edges at range granularity.
  - After the fixes: 0 of 72 SI-committed histories with the landing check are below SI, and the landing check's own outcomes (correct, broken, rejected) are unchanged in every cell.
- **Was open: the landing check is conservative about high stale reads.** Reading a whole module made any concurrent change to it a high-severity stale read, which inflated rejections (point 3). Addressed by symbol-aware stale reads, below.

**Limits of this experiment:**
- Two seeds per cell, so differences under about 5% are noise.
- `repair` is scripted. It fixes arity, which is the only semantic error this workload has, and it resolves only add/add conflicts. A real agent's repair is broader and less reliable.
- The 0.2 recovery cost is an assumption. The `--recovery-cost` sensitivity in `runs.json` shows that check+repair falls from 36.5 to 29.4/h (mean over skews) as the cost goes from 0.1 to 1.0.

## Symbol-aware stale reads (2026-10-21)

`landing.stale_reads: "symbol"` (the new default) rates a stale read by whether the transaction's *own changes* depend on the symbols that changed, rather than by whether its Read covered them:
- **high:** its changed lines reference a changed symbol by name, or it modified that symbol.
- **medium:** a targeted read of the symbol's lines, but the change doesn't use it.
- **low:** otherwise, including whole-file reads.
- Where symbols aren't available (no parser, or a change in imports or top-level code), it falls back to `"lines"`.

This is the same sweep as the recovery experiment (108 runs, seeds 1–2), compared cell by cell with `2026-10-20-recovery`.

| condition | recovery | skew | rejections | correct /8 | broken | projected/h | vs fair baseline+redo |
|---|---|---|---|---|---|---|---|
| check | redo | 0 | 2 → 2 | 7.5 → 7.5 | 0 → 0 | 36.2 → 36.3 | −16% → −16% |
| check | repair | 0 | 2 → 2 | 7 → 7 | 0 → 0 | 37.6 → 37.6 | −13% → −13% |
| check | redo | 0.8 | 2.5 → 2.5 | 7.5 → 7.5 | 0 → 0 | 31.8 → 31.8 | −1% → −1% |
| check | repair | 0.8 | 2 → 2 | 7.5 → 7.5 | 0 → 0 | 33.2 → 33.2 | +3% → +3% |
| check | redo | 1.5 | 4 → 2.5 | 7.5 → **8** | 0 → 0 | 30.9 → **36.9** | −20% → **−5%** |
| check | rebase | 1.5 | 2.5 → 2 | 6.5 → 6.5 | 0 → 0 | 34.0 → 34.5 | −12% → −11% |
| check | repair | 1.5 | 3 → 2 | 6.5 → 6.5 | 0 → 0 | 35.9 → 37.0 | −8% → −5% |

`warn+check` and `leases` move the same way (full comparison in `report.md`). Without the landing check, conditions are unchanged, as expected.

**1. Correctness: broken integrations stay at 0 in every condition with the landing check (54 of 54 runs).** But the first version of this change did break main. In the regression test (`check`+`repair`, seed 4, skew 1.5), a caller landed with a stale arity:
- Its first rejection now named `f3_3 (body)` accurately, where it used to name every symbol in the module `(signature+body)`. So the scripted repair re-read nothing.
- Its rebase then carried the base past a concurrent *signature* change to `f3_3`. After that, nothing was concurrent, so neither the stale-read nor the write-skew check (both compare base → target) looked at it.
- The old landing check had the same hole. It was only saved because the over-broad labels made repair re-read the module.
- The fix: reads from before a snapshot refresh are compared from the version actually read to the target. They're high when the transaction's changes use a symbol whose signature changed since that version, and they're cleared by re-reading. This is write skew across a refresh. It's tested in `crates/conformance/tests/write_skew.rs`, and the seed-4 case now lands 8/8 correct, against 7 before this change.

**2. Over-rejection: stale reads stopped blocking changes that don't depend on them.**
- Across the 54 runs with the landing check, rejection events fell from 131 to 113.
- Rejections with a high `stale_read` among their blocking findings fell from 42 to 9, and stale-read-*only* rejections from 21 to 0.
- The 9 that remain are genuine dependences: each comes with a `write_skew` on the same function (e.g. `caller f2_3` against a concurrent `signature f2_3`).
- Correct integrations rose from 387 to 390.

**3. Throughput: the gain is concentrated where contention is high.**
- At skew 1.5, `check`+`redo` goes from −20% to −5% against the fair baseline, and `check`+`repair` from −8% to −5%.
- At skew 0 and 0.8 the numbers don't move. There, every stale-read rejection also had a `ww` or `write_skew` finding, so dropping the stale read didn't avoid the rejection.
- What remains of the landing check's cost is first-committer-wins `ww` conflicts (here callers appended to the same module) plus genuine write skew. The next section makes `ww` symbol-aware.

**Limits:**
- The same two seeds as before, so differences under about 5% are noise. The skew-1.5 `redo` gain (+6 projected/h, +0.5 correct) is above that.
- Matching is by name. In this workload names are unique, so name matching is exact. In a real codebase, common names (`get`, `run`) err towards high, which costs throughput but not safety.
- The pre-refresh rule is signature-only, mirroring `write_skew`. A body change absorbed by a rebase isn't flagged, which is the same trust the landing check already places in body changes.

## Symbol-aware ww (2026-10-21)

`landing.ww: "symbol"` (the new default) treats one kind of line overlap as independent: two insertions at the same place that add only new, differently named definitions. Such a pair is a low `ww`, and `mascc land` merges it by keeping both additions, the target's first. Everything else keeps its line-level judgement. In this workload the case is two `caller` tasks appending a new function, and its test, to the end of the same module. git reports that as a textual conflict.

This is the same sweep (108 runs, seeds 1–2), compared with `2026-10-21-symbol-stale`. *vs fair baseline* is against `baseline`+`redo` at the same skew.

| condition | recovery | skew | rejections | correct /8 | broken | projected/h | vs fair baseline |
|---|---|---|---|---|---|---|---|
| check | redo | 0 | 2 → 1 | 7.5 → 7.5 | 0 → 0 | 36.3 → 39.6 | −16% → −8% |
| check | rebase | 0 | 2 → 1 | 7 → 7 | 0 → 0 | 36.0 → 40.6 | −17% → −6% |
| check | repair | 0 | 2 → 1 | 7 → 7 | 0 → 0 | 37.6 → 40.6 | −13% → −6% |
| check | redo | 0.8 | 2.5 → 2.5 | 7.5 → 7.5 | 0 → 0 | 31.8 → 31.8 | −1% → −1% |
| check | repair | 0.8 | 2 → 2 | 7.5 → 7.5 | 0 → 0 | 33.2 → 33.2 | +3% → +3% |
| check | redo | 1.5 | 2.5 → 2 | 8 → 8 | 0 → 0 | 36.9 → 39.5 | −5% → **+2%** |
| check | rebase | 1.5 | 2 → 1.5 | 6.5 → 6.5 | 0 → 0 | 34.5 → 37.5 | −11% → −3% |
| check | repair | 1.5 | 2 → 1.5 | 6.5 → 6.5 | 0 → 0 | 37.0 → 37.5 | −5% → −3% |
| ci | redo | 0 | conflicts 1 → 0.5 | 8 → 8 | 0 → 0 | 42.8 → 44.8 | −1% → +4% |

**1. Correctness: broken integrations stay at 0 in every condition with the landing check (54 of 54 runs).** In `ci`, three candidates that used to stop at a textual conflict now merge, and the test check then rejects them: a `caller f2_3` against a concurrent signature change. Under `check`, the same change is blocked earlier by its `write_skew` finding. Checks remain part of the safety argument: the merge resolution only claims the two additions are textually independent.

**2. Over-rejection: append-append conflicts no longer cause any rejections.**
- Across the 54 runs with the landing check, rejection events fell from 113 to 90.
- Rejections whose only blockers were unattributed `ww` (no symbol: the appends) fell from 23 to 0.
- What blocks now is genuine: 21 rejections are two agents editing the same function body (`ww f0_1 (body)`), and 69 involve `write_skew`.
- Correct integrations are unchanged (390). The gain is less wasted work: fewer recoveries for the same result.

**3. Throughput: the landing check now matches or beats the fair baseline at high skew, and loses less at skew 0.**
- At skew 1.5, `check`+`redo` goes from −5% to +2%.
- At skew 0, the landing check's loss roughly halves, from −13…−17% to −6…−8%.
- Skew 0.8 doesn't move. Its rejections were already all `write_skew` or same-body `ww`.
- `ci` gains too (+3…+6% at skew 0 and 1.5), because it also lands through `mascc land`. The baselines merge with plain `git merge`, so part of this gain is a better merge, not better validation. A baseline with an equivalent merge driver would close that part of the gap.

**Limits:**
- These are the same two seeds, so differences under about 5% are noise.
- The resolution is deliberately narrow. Concurrent additions that also add a statement outside a definition (`register(f)`), a comment, or an import still conflict. So do additions next to an edit of existing code, and the same name added on both sides. Real codebases often append to registries and import lists, which this doesn't cover.
- Only the `merge` strategy resolves; `rebase` still stops at the conflict.

## Long-lived agents and transaction boundaries (2026-10-22)

In the per-task mode above, each task gets its own workspace, branch, session and prompt, so every boundary policy in `mascc history` forms the same transactions. The comparison the design calls for couldn't be run. `--long-lived` changes the agents, not the tasks:
- each of the `--agents` workers keeps **one workspace and branch** (`w0`, `w1`, …) for the whole run and pulls tasks from a shared queue;
- **one prompt per task**, and a **new session every `--session-every` tasks** (default 3);
- it **commits after every task** and **lands every `--land-every` tasks** (default 2), plus whatever is left when the queue empties;
- before each task it **rebases onto main** (`--no-rebase` turns this off). A rebase in the middle of an unlanded batch is a snapshot refresh inside one branch transaction. A rebase that conflicts is skipped;
- a failed landing is recovered **for the whole batch**: `redo` resets the branch to main, tells mascc the transaction aborted (`mascc drop`, as an orchestrator would) and requeues the batch's tasks; `rebase`/`repair` fix the branch in place, as one new prompt. An in-place recovery is charged `recovery-cost` once per batch;
- a task whose commit a rebase dropped as already on main (another agent made the identical change) is counted *subsumed*, not correct.

Every run now also records the same history under every policy (`mascc history --compare --granularity range`, all work and committed work), in `runs.json` and a "Boundary policies" table in `report.md`.

The sweep: 12 tasks, 3 agents, skew 0 / 0.8 / 1.5, seeds 1–2, conditions `baseline`, `ci`, `check`, `warn+check`, recovery `redo` and `repair`: 48 runs per mode. The per-task sweep uses the same parameters, for comparison.

**1. The policies now differ.** Mean transactions per run, condition with the landing check:

| policy | per-task | long-lived | calls per transaction (long-lived) |
|---|---|---|---|
| branch | 10.9 | 6.4 | 6.6 |
| session | 10.9 | 3.4 | 7.6 |
| prompt | 10.9 | 12.1 | 3.5 |
| head-epoch | 11.0 | 11.6 | 3.6 |

In per-task mode they agree (head-epoch differs only where a rebase recovery moved HEAD). This is the workload step 1 of v2 asked for.

**2. Under the branch policy, the landing check no longer keeps committed history at SI.** In per-task mode, the committed histories of runs with the landing check had no below-SI cycles (71% serializable, the rest G2 only, as in every earlier sweep). In long-lived mode the same landing check leaves a mean of 1.3 below-SI cycles per run (G-single), and only 17% of committed histories are serializable. Main still never broke: 0 broken in all 24 long-lived runs with the landing check. Inspecting one (`check`+`redo`, skew 0.8, seed 2):
- w0's transaction read `pkg/m1.py` for its first task, then rebased onto main before its second task, which brought in w2's landed change to `m1.py` and `m2.py`. Its second task then read and wrote `m2.py`.
- So one transaction read from two snapshots: `m1.py` before w2's commit (an rw edge to w2) and `m2.py` after it (a ww edge from w2). That's a G-single cycle by Adya's definitions, and the checker is right to report it.
- The landing check didn't object, and nothing broke: its checks start from the refreshed base, and w0's first task didn't depend on what w2 changed in `m1.py`.

This is v1's definition at work: a refresh is "the same transaction with a new base", so a transaction can read two snapshots, and SI can't be claimed for it. v2's per-read validation states the guarantee that actually holds: each read is checked against the version it saw.

**3. Finer and coarser policies need care to compare.**
- *prompt* and *head-epoch* report more cycles than *branch* in without the landing check runs (3.5 vs 1.4 below SI). Tasks on one branch share a workspace, so a task sees its predecessors' uncommitted writes: there's no isolation between transactions at that grain. Comparing them fairly needs the savepoint semantics in v2.
- *session* looks best (58% serializable), but for the wrong reasons. A group that contains any aborted work is dropped whole, and coarse groups turn edges into internal ones. Session groups span more branch transactions, so both effects grow.
- *Committed* rows for without the landing check per-task runs are trivially serializable: nothing in them calls `mascc land` or `mascc done`, so no transaction is ever recorded as committed. In long-lived mode the harness declares commits with `mascc done`.

**4. A landing-check miss in the per-task sweep: warnings are dirty reads.** (Closed by `landing.reads: "per-read"`; see the next section.) `warn+check` broke main in 3 of 12 per-task runs (skew 0.8, seeds 1 and 2), the first broken integration through the landing checks in any recorded sweep. Both seeds have the same cause:
- t4 (a new caller of `f2_3`) got a live warning that t5 was changing `f2_3`'s signature, *uncommitted*. The adapting agent updated its call to the new arity and landed first. Main still had the old signature, so the suite failed.
- The landing check compares T only with committed changes, and main's `f2_3` hadn't changed since T's base, so there was nothing to flag.
- The agent read uncommitted work through the notification channel: a dirty read, which SI forbids and workspaces were supposed to prevent. The long-lived sweep didn't hit it, and earlier sweeps (8 tasks, 4 agents) didn't either: it needs the caller to land before the signature change.
- Until 2026-10-21 the `lines` stale-read rule happened to block t4 (it read `m2.py`, whose `f2_2` main had changed). The symbol rule correctly finds no dependence on `f2_2`, so that accidental protection is gone. The fix belongs in v2: a delivered warning counts as a read of the version it describes, validated at commit like any other read.

**5. Throughput (projected per hour, vs `baseline`+`redo` at the same skew).** Long-lived agents land fewer, larger batches (6.3 landings per run against 11), and a failed landing costs the whole batch. All conditions do less correct work per hour (baseline at skew 0: 23.4 against 28.6). The landing check fares relatively better (+7…+18% at skew 0 and 0.8, against −10…+13% per-task), mainly because without the landing check long-lived runs break main more often (baseline averages 1 broken integration per run in 4 of its 6 cells). These are two seeds of 12 tasks each, so differences under about 10% are noise.

## Per-read validation (2026-10-22)

`landing.reads: "per-read"` (v2, step 2) checks each read against the target from the base of the HEAD it was made at. It also treats delivered live warnings as reads: a change that uses another transaction's *uncommitted* signature change can't land before that transaction (`dirty_read`). `mascc history --reads read-committed` judges committed histories the same way: only reads the reader's change depends on form edges, and warning-reads from a sender that committed later, or never, are dirty reads (G-SIa).

Four sweeps with the same parameters as the previous section (12 tasks, 3 agents, 48 runs each): {per-task, long-lived} × {snapshot, per-read} landing check. Each run is judged by both checkers. One harness change since the previous section: a `repair` recovery now also re-reads the files that stale-read and dirty-read findings name, as their messages tell the agent to. Without that, a stale read from before a rebase stays stale forever under per-read, and the task is given up after its recoveries: in a first per-read sweep, 6 tasks per condition with the landing check, against 1 under snapshot. That changes some `repair` cells of the snapshot runs too, so compare within this section only.

**1. The dirty-read miss is closed.** Per-task `warn+check`, 12 runs:

| landing.reads | broken | correct | rejections | committed: per-read checker serializable | dirty reads in committed work |
|---|---|---|---|---|---|
| snapshot | **3** | 127 | 26 | 9 / 12 | 3 |
| per-read | **0** | 130 | 29 | **12 / 12** | 0 |

The per-read checker finds exactly the landing check's misses: its 3 dirty reads are the 3 broken landings. Over all runs with the landing check in all four sweeps, the per-read checker finds every committed history serializable under the per-read landing check (48 of 48). Under the snapshot landing check it does too, except those 3. `check` without warnings is unchanged, as it should be: no warnings, nothing to read dirty.

**2. The long-lived "below SI" histories come from reads the changes don't depend on.** With every read counted, 9 of the 12 committed histories in each long-lived condition with the landing check are below SI, under either gate. With dependency reads only, all 24 are serializable under each gate. The cycles are real by Adya's definitions: one transaction read from two snapshots, before and after a mid-branch rebase. But the read on the older snapshot was of code its change doesn't use. That's what the per-read landing check claims and the per-read checker confirms. Serializability with respect to the reads the writes depend on is a weaker criterion than Adya's over all reads, and both are reported. Two checker fixes were needed to get there:
- an open transaction whose workspace is gone is treated like an abandoned one, its change recovered from its branch;
- a read made at a HEAD containing the writer's landed commit counts as having seen the writer's change. After a rebase the agent reads main's merged version, whose content hash matches neither side's own write.

The all-reads checker keeps the second gap. It's left as it was, so earlier results stay comparable.

**3. Cost: small, and only where it buys something.**
- Per-task, the per-read landing check adds 3 rejections over 24 runs with the landing check, all in `warn+check`, where they're the dirty reads that used to break main. Projected throughput for `warn+check` at skew 0.8 goes up: 20.3 → 21.2 (`redo`) and 23.6 → 25.6 (`repair`), because nothing broken lands.
- Long-lived, it adds 4 rejections over 24 runs with the landing check, all at skew 0: one per condition under `redo` and one under `repair`. Each is a body change, absorbed by a mid-branch rebase, that the task's change uses. That costs 7% projected throughput under `redo` (26.4 → 24.6), 1% under `repair`, and nothing at skew 0.8 or 1.5. The snapshot landing check lets these through on trust (its pre-refresh rule checks signatures only), and nothing broke. So they're the price of the stronger claim, not avoided bugs.
- The commit-dependency rule can reject a change that uses a symbol it was told about without acting on the warning. The sweeps don't separate those cases: all 3 per-task `dirty_read` rejections were real.

**Default:** `landing.reads` stays `"snapshot"` for now. Per-read closes a real miss at a small cost, but two seeds of 12 tasks are thin evidence for changing what every user gets. The next step is the contention manager: a `dirty_read` should *stall* until the sender lands, not cost a recovery.

## Contention management (2026-10-30)

`landing.contention` puts a contention manager between conflict detection and rejection:
- **stall:** a landing whose only blockers are dirty reads of still-open senders is deferred until the sender lands, then validated again;
- **stall+reserve:** a task rejected twice also reserves its files, so other landings that touch them wait for it.

The harness keeps a deferred agent in its slot, idle, until main moves. That idle time is charged as agent work (*stallWork*), in both throughput projections. Per-task tasks carry `MASCC_TASK`, so a reservation survives a redo. Six sweeps: {per-task, long-lived} × {off, stall, stall+reserve}, all with `landing.reads: "per-read"`, otherwise as before (12 tasks, 3 agents, 48 runs each).

**1. Correctness holds.** 0 broken integrations in every run that lands through the landing check (`check`, `warn+check`, `ci`) in all six sweeps: 216 runs. The harness never had to break an all-waiting standstill (*waitBreaks* = 0), and the per-read checker finds every committed history serializable, except one long-lived `ci` run, as before. Getting there took one fix. The first version of these sweeps broke main twice (long-lived `warn+check`, seed 1, skew 0) under every setting, `off` included. The cause was the rule that makes stalling pay off: once the sender lands, a delivered warning counts as a read of its landed version. That rule must not apply when the agent wrote the dependent code *before* the warning arrived. Here a branch's earlier task had called `f1_2` with its old arity, and the warning about `f1_2`'s new signature came during a later task. A warning now counts only if every file that uses something the noticed file defines was first written after the warning (crates/conformance/tests/contention.rs).

**2. Stalling turns dirty-read rejections into waits; it pays when recovery is expensive.** Dirty reads only arise with warnings, so only `warn+check` changes. Per-task, 12 runs:

| contention | rejections | recoveries | deferrals | correct | broken |
|---|---|---|---|---|---|
| off | 22 | 23 | 0 | 131 | 0 |
| stall | **17** | **18** | 5 | 131 | 0 |
| stall+reserve | 17 | 18 | 6 | 131 | 0 |

The cell where dirty reads happen is skew 0.8:
- **Under `redo`:** stalling saves 1.5 units of agent work per run, at a cost of 0.66 units of waiting. Projected throughput goes from 21.5 to 21.9 per hour (+2%).
- **Under `repair`,** where a recovery costs only 0.2 units, the wait costs more than the recovery it saves: 24.0 to 23.9 per hour (−1%).
- That is the expected trade-off: stall when an abort is more expensive than a wait.
- **Compared with the earlier per-read sweep** (`2026-10-22-per-task-per-read`), `off` already rejects less: 22 against 29. That's the warning-read rule on its own, without stalling. After the sender lands, a change that adapted to the warning no longer trips `write_skew`.

**3. The starvation guard rarely has anything to do here.** Over the 72 runs of the two `stall+reserve` sweeps, reservations were granted 11 times, and 2 landings waited for one. Give-ups didn't change: 1 per-task `check` task in each setting, whose retries kept failing on its own findings, not on a moving target. Cost: within noise, −1% at skew 1.5 under `redo`. With at most 2 recoveries per task and 12 tasks, the workload doesn't produce the long, repeatedly invalidated tasks the guard is for. A workload with a hot file and long tasks would be the test.

**4. Long-lived: nothing to manage.** No dirty-read rejections occurred, so nothing was deferred. The one reservation (in `ci`) changed nothing, because long-lived branches carry no task key: a redo aborts the transaction, which ends its reservation.

**Defaults:** `dirty_reads: "stall"` (it only acts under `landing.reads: "per-read"`); `starvation_after: 0` (off) until a workload shows starvation.

## Starvation (2026-10-31)

The previous section's workload rarely starves anything, so `--profile hot` builds one that does:
- **One long task:** a `sweep` that rewrites the body of every function in the hot module `m0` (6 functions, one edit each: 8 steps).
- **A stream of 23 short tasks:** body edits, three quarters of them to `m0`'s functions.
- **How the sweep starves:** each short edit to `m0` that lands while the sweep is in flight overlaps one of its edits, which is a first-committer-wins conflict. Under the landing check that's a high `ww`; under `ci` and `baseline` it's a textual conflict. After 2 recoveries the sweep is given up.

3 seeds × skew 0 and 1.5 × `redo`/`repair`, 3 agents; `check` and `ci` with `stall` vs `stall+reserve` (reservation after the 2nd rejection), and `baseline` for reference.

**1. Without the guard, the long task starves; with it, it always lands.** The sweep's outcome, out of 12 runs each:

| | sweep landed | tasks given up | correct (sum) | broken |
|---|---|---|---|---|
| baseline (git merge) | 5 / 12 | 7 | 251 | 0 |
| check, stall | 4 / 12 | 8 | 250 | 0 |
| check, stall+reserve | **12 / 12** | **0** | 255 | 0 |
| ci, stall | 5 / 12 | 7 | 251 | 0 |
| ci, stall+reserve | **12 / 12** | **0** | 259 | 0 |

After its second rejection the sweep reserves `m0`, short edits to it wait, and its third attempt validates against a target that stays still. The guard granted 33 reservations across the 24 runs. There were no standstills after two fixes the calibration runs found:
- a task whose redo turned out empty (already on main) kept its reservation, because nothing ever landed to release it. `mascc land` now releases it on "nothing to land", and the harness releases it for a task that finishes empty;
- all agents waiting for a reservation whose task's redo hadn't started could hold every slot, so the redo never started. The harness now starts queued work when every agent is waiting; an orchestrator has to do the same. Once the first fix was in, the final sweeps never needed this (*slotBorrows* = 0), but it stays as the safeguard.

**2. The price is throughput, as fairness usually costs.** Agents waiting for `m0` sit idle (1.1–2.1 task units per run), and short edits that waited then conflict with the sweep that landed, so the abort moves from the long task to cheaper ones. Two measures:

| | projected/h vs baseline+redo (task units) | correct per 100 agent steps, idle included |
|---|---|---|
| check, stall → stall+reserve (redo) | −5% → −13% (skew 0), −1% → −8% (skew 1.5) | 28.3 → 26.1 |
| ci, stall → stall+reserve (redo) | −1% → −3% (skew 0), −1% → −8% (skew 1.5) | 29.6 → 28.1 |

Both count the sweep as one task, although it does the work of six short edits. Weighted by size, the 8 more sweeps landed per 12 runs are worth about 40 more short-edit units, which more than covers the loss. Which reading is right depends on whether long tasks matter, which is the orchestrator's call.

**Default:** `starvation_after` stays 0 (off). Turn it on (2 is what was measured) when long tasks must not be given up, or when rejected tasks are expensive to redo.

## Integration granularity (2026-11-02)

The first experiment of the recovery-cost thesis (v2 step 4). It's the long-lived workload with everything held fixed but how many tasks a branch lands at once: `--land-every` 1, 2 or 4. Settings: 12 tasks, 3 agents, sessions of 3 tasks, a rebase before each task, `landing.reads: "per-read"`, `contention: stall`, skew 0 / 0.8 / 1.5, seeds 1–2: 6 runs per condition, recovery and batch size (48 per batch size). With `--land-every 1` each task lands before the next starts, the blocking end of the document's speculation question; 2 and 4 build tasks on unlanded predecessors.

| | land every | landings | failures (rejections + conflicts) | tasks redone | projected/h |
|---|---|---|---|---|---|
| check, redo | 1 | 66 | 14 | 12 | 28.3 |
| | 2 | 37 | 16 | 31 | 22.7 |
| | 4 | 23 | 13 | 40 | 20.7 |
| check, repair | 1 | 64 | 15 | 3 | 29.4 |
| | 2 | 39 | 15 | 20 | 24.5 |
| | 4 | 24 | 14 | 37 | 20.7 |
| ci, redo | 1 | 68 | 6 | 6 | 31.3 |
| | 4 | 23 | 12 | 39 | 20.9 |
| baseline, redo | 1 | 68 | 11 | 11 | 29.3 |
| | 4 | 25 | 11 | 39 | 20.0 |

(`warn+check` follows `check`; the full tables are in the reports.)

**1. Larger units of integration cost throughput by discarding more, not by conflicting more.** Under the landing check, failures per 6 runs stay flat (13–16) as batches grow, but each failure throws away the whole batch. Tasks redone go 12 → 31 → 40, and projected throughput falls by a quarter (28.3 → 20.7). This is the recovery-cost thesis, measured with the workload held fixed. Two more effects:
- **In-place repair stops working on batches.** Under `repair`, redone tasks go 3 → 20 → 37: rebasing a multi-task batch hits conflicts the repair can't resolve, so it falls back to a redo.
- **Without the landing check, runs break main more as batches grow** (`baseline`: 3 → 8 → 10 broken). Under every condition with the landing check it stays 0, in all 108 runs. The per-read checker finds every committed history serializable (108/108).

**2. Where the discarded work is.** For each rejected batch, match the symbols its blocking findings name against the batch's tasks (a heuristic: a finding names symbols on both sides). Under `check` and `warn+check`:

| | tasks in rejected batches | implicated by name | keepable by **prefix** landing | keepable by landing **every non-implicated task** |
|---|---|---|---|---|
| land every 2 | 99 | 71 (72%) | 12 (12%) | 28 (28%) |
| land every 4 | 184 | 88 (48%) | 15 (8%) | 96 (52%) |

The implicated task is often the first of its batch, so a valid prefix is rare: prefix landing would keep only 8–12% of the discarded tasks. Landing the non-implicated tasks and recovering only the implicated ones would keep 28–52%. That needs the kept checkpoints not to depend on the dropped ones. Under `--land-every` > 1, a task builds on its predecessors' unlanded code, which is the speculative dependency to check. Checkpoint attribution gives the reads to check it with.

**3. The fixes this sweep forced.** The first two runs of this sweep found a landing-check miss and six checker disagreements, all fixed before these numbers:
- **The miss:** a re-read made for a later task cleared an earlier stale use of a changed signature, and main broke at `--land-every 4`. A re-read or warning now clears it only if the lines using the changed signature were written after it.
- **A false rejection:** a warning about a body change was treated as conveying a later signature change.
- **Checker artifacts:** no-op writes, writes a rebase dropped, rebases not treated as reads of the merged code, warnings not treated as reads, and calls to a signature that was already on main from another transaction.

Each of the checker fixes aligns the checker with the landing check's definitions. That makes it a better check of what the landing check claims, but a less independent one. The independent ground truth is still the test suite: 0 broken.

## Selective landing (2026-11-03)

`landing.scope: "selective"` (v2 step 4) lands the checkpoints of a blocked batch that no finding implicates and that don't depend on one that is, and recovers only the rest. Same workload and seeds as the previous section, compared with its whole-batch runs; 6 runs per cell.

| | land every | landing | correct | given up | tasks redone | projected/h |
|---|---|---|---|---|---|---|
| check, redo | 2 | whole → selective | 65 → 65 | 0 → 0 | 31 → 26 | 22.7 → 23.9 (+5%) |
| | 4 | whole → selective | 64 → **67** | 2 → **0** | 40 → 32 | 20.7 → **23.3** (+13%) |
| check, repair | 4 | whole → selective | 64 → 64 | 2 → 1 | 37 → 27 | 20.7 → 22.9 (+11%) |
| warn+check, redo | 4 | whole → selective | 62 → **67** | 4 → **0** | 41 → 32 | 20.0 → **23.2** (+16%) |
| ci, redo | 4 | whole → selective | 64 → 67 | 2 → 0 | 39 → 28 | 20.9 → 24.2 (+16%) |

(`--land-every 2`: +4–5% in every cell; full tables in the reports.)

- **It recovers part of what larger batches lose.**
  - At `--land-every 4`, 5–7 partial landings per cell kept 8–10 tasks that whole-batch landing threw away.
  - Tasks redone fell by a fifth to a quarter, give-ups to 0–1, and projected throughput rose 11–16%.
  - At `--land-every 2` batches are small, so there's less to keep: 2–3 partial landings per cell, +4–5%.
- **It doesn't close the gap.** Landing every task is still best: 28.3 for `check`+`redo`. Selective landing at `--land-every 4` (23.3) recovers about a third of the loss from batching (28.3 → 20.7). The rest is batches whose implicated task comes first, or whose later tasks depend on it. The closure holds those back, as it must.
- **It's safe:**
  - 0 broken in all 72 runs;
  - every committed history serializable under the per-read checker, 72/72;
  - the landing check's checks run on each partial candidate.
- **The earlier estimate held up.** From the whole-batch findings I estimated 28–52% of tasks in rejected batches could be kept; the dependency closure keeps fewer, 8–10 per cell at `--land-every 4`. That's the gap between "not implicated by name" and "safe to land without the rest".

## What replay can't capture

- **Adaptive LLM behavior.** A real agent may re-read, re-plan, ask, or ignore a warning. The reaction models (`ignore`, `reread`, `adapt`) are crude stand-ins. That's the known limit of Experiment A in the research proposal.
- **Realistic task durations and costs.** Hence `projectedPerHour`. Token costs aren't modeled at all.
- **Semantic correctness beyond arity.** The tests check that calls match signatures, not behavior.
- **Real codebases.** Contention structure, test quality and CI cost all differ.

## Live agents (Experiment B): harness and calibration (2026-11-03)

`mascc-bench live` runs the replay workload with real agents. Each task becomes a natural-language prompt in its own workspace. By default it uses `claude -p`, with:
- only mascc's hooks (`--setting-sources local --strict-mcp-config --disable-slash-commands`);
- edits accepted, and Bash limited to reading and running the tests;
- `--max-budget-usd` per agent run, and a timeout.

Integration, ground truth and recovery follow the per-task replay: a rejected task is rebased and gets a repair turn with the landing check's reasons, then a redo. Each rejection is probed by merging the branch onto main and running the hidden oracle, which says whether the rejection was necessary.

```bash
target/release/mascc-bench live --dry-run --calibrate                      # prompts and the agent command; no model
env -i HOME="$HOME" PATH="$PATH" USER="$USER" TERM=xterm target/release/mascc-bench live --calibrate
env -i HOME="$HOME" PATH="$PATH" USER="$USER" TERM=xterm target/release/mascc-bench live --conditions baseline,check,warn+check --repeat 2
```

**Calibration** (seed 1, skew 0.8, model `haiku`, 3 agents, one task of each kind, `check`):
- **All three landed,** with 0 broken and a serializable committed history.
- **Cost per task:** $0.027 for the body change (4 turns), $0.042 for the signature change (7), $0.045 for the new caller (9). The mean is $0.038 per task, mostly cached input. Each agent run took 9–18 s.
- **Bash:** 3 of 16 calls, all `python3 run_tests.py`. A test run executes every module, so it's a read of the whole repository that mascc can't see.
- **A harness bug it found:** in a first attempt, the tests wrote `__pycache__/*.pyc` files into the workspaces and the harness committed them. Every landing then conflicted, and main's workspace refused fast-forwards. That produced 4 rejections, all of which the probe judged would have passed. The workload now ignores bytecode, and test runs set `PYTHONDONTWRITEBYTECODE`.

### Run with Codex

Install Codex CLI 0.163 or later and sign in before running the benchmark. Build the harness with `cargo build --release -j 4 -p mascc-bench -p mascc-cli`. Add `--agent codex` to use `codex exec` instead of Claude Code:

```bash
target/release/mascc-bench live --dry-run --agent codex
env -i HOME="$HOME" PATH="$PATH" USER="$USER" TERM=xterm target/release/mascc-bench live --agent codex --calibrate
env -i HOME="$HOME" PATH="$PATH" USER="$USER" TERM=xterm target/release/mascc-bench live --agent codex --model gpt-6-luna --conditions baseline,check,warn+check --repeat 2
```

`--agent claude` is the default. Its default model stays `haiku`. Codex defaults to `gpt-6-luna`; use `--model` to select another model available to your account. `--calibrate` runs one task of each kind under `check`. For a smaller check, use `--only 0 --conditions check --max-recoveries 0`. `--timeout-min` applies to both agents, including repair attempts.

For each Codex process, the harness creates a temporary `CODEX_HOME`. It copies `auth.json` from your existing `CODEX_HOME`, or from `~/.codex` if that variable is unset. The copy has private file permissions and is deleted after the process exits (the rollout is copied out first; see “What Codex agents saw”). Token refreshes affect only the copy. The harness does not change your login, settings, hooks or trust entries. A login stored only in the OS keyring cannot be copied this way: use file-based credentials or pass `CODEX_API_KEY` in the environment. The clean-environment commands above keep file-based login working; they do not keep API-key environment variables.

When the condition uses mascc, the harness generates hooks with `mascc setup --agent codex --print` and puts them in the temporary home's `hooks.json`. Codex exec reads hooks from that location. `--dangerously-bypass-hook-trust` allows these generated hooks to run for this process without saving trust. For conditions without mascc (`none` and `none+ci`), no hook file is supplied and the Codex hooks feature is disabled. The controls themselves are defined by the live harness. See the [official hook documentation](https://learn.chatgpt.com/docs/hooks).

Codex runs non-interactively with the `workspace-write` sandbox and approvals set to `never`. It can edit the workspace and run shell commands. Web search and subagents are disabled. Both agents receive the same prompt: work only in this directory, leave edits uncommitted, and run the generated tests once. Codex has no equivalent of Claude's `--allowedTools` list, so its shell can run more commands inside the sandbox. This is a permissions difference between the two benchmark agents.

**Claude's tool allowlist.** Claude runs with `--permission-mode acceptEdits` and an `--allowedTools` list (`TOOLS` in crates/bench `live_agent.rs`); a call outside it is denied, since nobody is there to approve it. Version 1 of the list had the Read, Edit, Write, Grep and Glob tools and, in the shell, `python3`, `ls`, `cat`, `grep`, `rg`, `head`, `tail`, `sed -n`, `git status`, `git diff` and `git log`. It was too narrow: in the 2026-11-23 delay sweep 173 of 197 Claude agent runs, and 15 of 16 in its rerun, had a denial, most of them a compound command with `echo` (`python3 run_tests.py; echo "exit=$?"`), usually retried in another form, and once a denied write left a task unfinished. Version 2 (from 2026-11-24) adds shell built-ins (`echo`, `printf`, `pwd`, `true`, `false`, `test`, `set -e`, `set -u`, `set -o pipefail`), read-only tools (`wc`, `sort`, `uniq`, `cut`, `tr`, `nl`, `od`, `diff`, `cmp`, `file`, `stat`, `basename`, `dirname`) and read-only git (`git show`, `git grep`, `git ls-files`, `git ls-tree`, `git rev-parse`, `git merge-base`). None of them reaches the network or runs another program. Writes from the shell are still not on the list (`sed -i`, `git -C <other directory>`, `find`); the agent writes with Edit and Write, or with a redirection, which Claude's own check keeps to the working directory. Each Claude result in runs.json has `allowlistVersion` (results without it ran with version 1), report.md has an *allowlist* line, and the report puts each version other than 1 in its own tables (*allowlist v2* in the heading), so runs before and after the change are never compared as one condition.

Codex has no equivalent of `--max-budget-usd`: **`--budget-usd` only limits Claude**. Use a small task selection, a timeout and a fixed model to control a Codex check. Codex's JSON events report input, cached input, cache writes, output and reasoning output tokens when available. The harness saves the native fields in each agent run's `usage` object. Codex's `inputTokens` includes cached input; Claude's `inputTokens` excludes it. Do not add Codex's `cacheReadTokens` to its `inputTokens`. Codex's `turns` counts completed exec turns, which can include several model requests; it is not Claude's model-turn count. See the [JSON event example](https://learn.chatgpt.com/docs/non-interactive-mode).

Codex 0.163 does **not** report dollar cost in these events. Its per-agent and total `costUsd` are `null`, and the console prints `unknown`. The harness does not estimate a price or treat missing cost as zero. A failed or timed-out process is discarded under the same recovery rules as Claude.

**Codex check (2026-11-06):** a three-task calibration with Codex CLI 0.163, `gpt-6-luna` and `--max-recoveries 0` landed all three tasks, with no broken integrations or agent failures. The hooks recorded 11 tool calls and 12 reads. The agents took 15.8-18.1 seconds each. Their combined usage was 165,034 input tokens (151,424 cached), 1,265 output tokens and 20 reasoning output tokens; cache writes were 0. Dollar cost was not reported. This checks that the runner works; it does not measure an effect of mascc.

### What Codex agents saw

mascc marks a warning as delivered when its hook returns the text. That does not show that the model received it. Codex drops the output of a hook that runs past its timeout (10 s in the hooks of `mascc setup`), and it may shorten or ignore output. So the harness keeps a transcript of each agent run and checks it.

- **Transcripts.** With `--keep-transcripts` (the default for `--agent codex`; `--no-keep-transcripts` turns it off), Codex runs without `--ephemeral`. After each run, the harness copies the rollout file (`sessions/**/rollout-*.jsonl` in the temporary `CODEX_HOME`) to `transcripts/<condition>-seed<k>-t<task>-<attempt>.jsonl` in the results directory. With several repetitions or workload settings, the name also has `-rep<n>` or `-tests<s>-cov<c>`. Rollouts contain no credentials. The harness still checks this: it removes every string from `auth.json` (before and after the run) and any API key in the environment, and prints a warning if it found one. For Claude, the flag is off by default; when it is on, Claude prints `stream-json` and the harness keeps that output in the same way, and (since 2026-11-26) Claude runs without `--no-session-persistence`: after the run the harness copies Claude's session file (`~/.claude/projects/<dir>/<session>.jsonl`, found by the session id of the `init` line) to `transcripts/<name>.session.jsonl`, without credentials, and removes it from `~/.claude`.
- **Where Codex 0.163 puts hook context.** We checked this with `codex exec` and a local test model server (no paid model call). A hook's `additionalContext` becomes its own rollout line: a `response_item` of type `message`, with role `developer`, the text in `content[].text`, and `"content_item_kinds": ["hooks.additional_context"]`. For a PreToolUse hook, this line comes before the tool runs. For a PostToolUse hook, it comes just before the tool's `function_call_output`. Codex sends it to the model with the next request. Codex exec does not write hook start or end events in the rollout, and a hook that timed out leaves nothing there. Long context is shortened ("Warning: truncated output …", then the start and the end of the text). mascc limits a delivery to 1,800 characters, below that limit.
- **In context.** In `runs.json`, each warning in `notes[]` has `inContext`. It is true when the warning's text, or its first 80 characters, is in a developer or user message of that agent run's transcript, so in the model's input. A repeated warning needs its own copy. It is false when the Codex transcript does not have it, and null when there is no transcript. For Claude, `stream-json` has no hook context, but Claude's session file has it: each hook's `additionalContext` is a line `{"type": "attachment", "attachment": {"type": "hook_additional_context", "content": [<text>], "hookEvent": "PostToolUse", …}}` (Claude Code 2.1.330). So with the session file kept, a Claude warning is in context when its text is in one of these attachments, and false when it is not; without it (runs before 2026-11-26), null.
- **Hook time.** mascc now records how long the delivering hook ran (`notification.hook_ms`, in ms from the start of the hook process). Each note has `hookMs`, and `timedOut` is true when `hookMs` reached the hooks' configured timeout. A hook that Codex stopped can end before mascc writes the time; then `hookMs` is null, and the transcript shows the warning as not in context.
- **In the report.** The warnings table has two more columns: *in context* (warnings found in the transcript, of all delivered) and *hook timeouts*. For each known pair, the per-pair table shows *inContext*. A list, "After the warning", gives the feature agent's next message or reasoning summary after the warning (at most 300 characters). It shows whether the agent noticed the change, and why it did or did not act on it. To read more, open the transcript and search for the warning's text.

## Live-agent pilot (2026-11-03)

3 Claude agents (`haiku`) on the replay workload: seed 1, skew 0.8, 12 tasks. Conditions `baseline` (git merge), `check` and `warn+check`, with `landing.reads: "per-read"` and `contention: stall`; 2 repetitions each, and at most 2 recoveries per task, repair first. Total cost **$2.90** for 89 agent runs, $0.033 per run. One task (t11) asks for the value its function already has, so it changes nothing, as in replay; 11 tasks per run can land.

| | landed / 11 | broke main | rejections | textual conflicts | agent runs | cost | Bash share of calls |
|---|---|---|---|---|---|---|---|
| baseline | 10, 11 | **1**, 0 | — | 1, 2 | 13, 14 | $0.43, $0.42 | 17%, 19% |
| check | 11, 11 | 0, 0 | 4, 5 | 0, 0 | 16, 17 | $0.52, $0.54 | 16%, 17% |
| warn+check | 11, 11 | 0, 0 | 3, 2 | 0, 0 | 15, 14 | $0.49, $0.49 | 18%, 21% |

**1. Safety holds with real agents.** The baseline broke main once, in the write-skew pair replay also hits:
- t5 changed `f2_3`'s signature and landed;
- t4's new caller of `f2_3`, written against the old signature, conflicted, was retried, and then landed with the old arity.

Under both condition with the landing check, main never broke in 4 runs, all 22 achievable landings happened, and every committed history is serializable under the per-read checker.

**2. Most rejections were necessary.** Each of the 14 rejections was probed by merging the branch onto main as it was and running the tests:
- **6 would have conflicted:** concurrent body edits to the same line (t6 and t7 both edit `f3_0`).
- **3 would have broken main:** t5's signature change, after a new caller of `f2_3` had landed. This is the reverse write skew, caught before landing.
- **5 would have passed the tests:**
  - 3 were t9, which made the same signature change t8 had just landed, so git merges the duplicate cleanly. The rejection is technically unnecessary but cheap: after repair, t9 landed its own change.
  - 2 were t3 (a new caller of `f1_3`). They were false positives, explained afterwards by rebuilding the repository and store at the moment of rejection and re-running validation. The finding was a high `stale_read` of `m1.py`, "your change uses `f1_3`". t2's signature change to `f3_3` had updated the call to `f3_3` inside `f1_3`'s body: a body-only change to a function t3 calls. That's now medium (next section). The harness now records each rejection's findings.

**3. Warnings roughly halved rejections** (check 9 → warn+check 5, over 2 runs each). 47 warnings were delivered. With n = 2 this is a direction, not an effect size.

**4. The landing check's cost is recovery turns.** Gated runs cost 15–25% more than the baseline: $0.49–0.54 against $0.42–0.43 per run, from the repair and redo turns. Warnings recover part of that.

**5. Observability: 16–21% of calls were Bash,** nearly all `python3 run_tests.py`. Each one executes every module, so it's a read of the whole repository that mascc can't see. Here that's harmless, since the agents read the files they change with the Read tool too. But it's the read-set gap RQ3 asks about, and real repositories will have more of it.

**Limits:** one seed, two repetitions, one model, a small synthetic repository with weak tests. The tests only check return types, so "would have passed" means "didn't break the types". Next steps: more seeds, a stronger model, and a real repository with real tests.

## Live-agent pilot of the v3 configuration (2026-11-04/05)

This is the setup of the 2026-11-03 pilot (3 `haiku` agents, seed 1, skew 0.8, 12 tasks, stall, at most 2 recoveries) with the v3 configuration:
- `landing.reads: "resting"`;
- `landing.scope: "maximal"`;
- every agent's workspace created by `mascc worktree new` (`--workspaces mascc`).

**Rep 1 is valid and directly comparable with the 2026-11-03 pilot:**

| | landed / 11 | broke main | rejections | probe of each rejection | cost |
|---|---|---|---|---|---|
| check, per-read (11-03, 2 reps) | 11, 11 | 0, 0 | 4, 5 | 4 of 6 probed would have passed | $0.52, $0.54 |
| check, v3 | 11 | 0 | **2** | 1 would have broken main, 1 would have passed | $0.46 |
| warn+check, per-read (11-03, 2 reps) | 11, 11 | 0, 0 | 3, 2 | 1 of 2 probed would have passed | $0.49, $0.49 |
| warn+check, v3 | 11 | 0 | **2** | 1 would conflict, 1 would have broken main | $0.45 |

- **The resting landing check caught the reverse write skew by itself, with the line to fix.** In both conditions t5 changed `f2_3`'s signature after a new caller had landed, and was rejected by the interface-write rule: ``pkg/m0.py: `return m2.f2_3(x) + 1` (a concurrent change) uses f2_3 as `def f2_3(x)`; your change makes it `def f2_3(x, p1)`: update that use``. The probe confirms the landing would have broken main.
- **The t3 false positive is gone.** Yesterday it was rejected twice for a body-only change; today it wasn't rejected.
- **One rejection would still have passed the tests:** t9 repeating t8's signature change, as yesterday (a `ww`).
- **Workspace ownership worked with real agents.** All agent workspaces were `mascc/t<N>` branches created by mascc, the hooks were captured in each, and nothing landed outside the integration branch.
- **Committed histories:** serializable under both the per-read and the resting checker, with 0 resting violations.

**Rep 2, on 2026-11-04, couldn't be measured.** Twice, the model slowed down, and most agent runs were killed at the timeout (19 of 28, then 36 of 54).
- The hooks weren't the cause. They took about 40 ms per call, as usual, and the stalled agents made no tool calls at all for 15 minutes before they were killed. They were waiting on the model.
- The first attempt showed a **harness bug, now fixed:** a killed agent's half-finished edits were integrated anyway. A signature change whose callers hadn't been updated yet landed and broke main. The landing check has no test checks in these conditions, and the change wasn't concurrent with anything, so validation couldn't catch it. The harness now discards a failed agent's work and redoes the task.

**Rep 2, rerun on 2026-11-05 (`2026-11-05-live-pilot-v3-rep2/`), is valid:** 0 agent failures, 11/11 landed in both conditions, 0 broken. Each condition had 3 rejections:
- t5's signature change, caught by the interface-write rule; it would have broken main;
- t7's concurrent body edit, a `ww`; it would have conflicted;
- t9 repeating t8's signature change, a `ww`; it would have passed.

**Both valid repetitions together, against the old landing check (`per-read`, `whole`) on the same setup:**

| | rejections (2 runs) | probed rejections that would have passed | broken | cost per run |
|---|---|---|---|---|
| check | 9 → **5** | 4 of 6 → **2 of 4** | 0 → 0 | $0.53 → **$0.46** |
| warn+check | 5 → 5 | 1 of 2 → 1 of 3 | 0 → 0 | $0.49 → $0.47 |

All 4 committed histories are serializable under both checkers, with 0 resting violations. The one unnecessary rejection left in each run is the duplicate signature change, a `ww` that costs one repair turn.

**Decision (2026-11-05): `landing.reads: "resting"` and `landing.scope: "maximal"` are now the defaults.** They were equal or better, and safe, in every comparison: 48 replay runs for the resting landing check, 96 for maximal landing, and 4 live runs. The earlier modes stay available. The benchmark pins its own modes, so earlier results remain reproducible.

**Limits:** two repetitions, one seed, one model, and a small synthetic repository with weak tests.

## Live agents without mascc: the controls, and efficiency metrics (2026-11-06)

`none` is the primary control for wasted work and awareness. `none+ci` is a merge queue, for reference: it checks a finished change at integration. It helps assess the landing backstop, but does not replace the comparison of early warnings against no warnings.

Every condition above runs mascc's hooks. Even `baseline` installs them; it only records. To compare a team **with** mascc against a team **without** it, `mascc-bench live` has two control conditions. They use no mascc at all: no hooks (no `--settings`), no mascc store, and no mascc commands.

- **`none`:** each agent works in a plain `git worktree add` workspace. A finished task is merged with `git merge`, as a team would do it by hand.
- **`none+ci`:** the same, with a merge queue. Before each merge, the harness merges the task onto main in a temporary workspace and runs the tests there. Main moves only if the tests pass.

The accounting is the same in every condition:
- **A textual conflict:** rebase, then a repair turn, then a redo if needed.
- **A rejection** (by mascc's landing check, or by the `none+ci` merge queue): the same recovery. Under `none+ci`, the repair turn gets the end of the test output, where the conditions with the landing check give mascc's findings.
- **A landing that breaks main** (possible under `none` and `baseline`): the harness counts it and reverts it. Then the task is redone from the new main, and the agent is told which tests failed. This is what a team does after post-merge CI finds the break. The redo is the cost of not checking before the merge, so it counts in the agent runs, time and cost.

Each run records these **metrics** in `runs.json` (under `metrics`), and `results.csv` and `report.md` show them per run and per condition:

| metric | meaning |
|---|---|
| `makespanS` | seconds from the first agent start to the last correct landing |
| `landMedianS`, `landMaxS` | per landed task: seconds from its first agent start to its landing (median, max) |
| `agentS`, `agentRuns`, `repairs`, `redos`, `turns` | agent time (summed over all runs), agent runs, and how many of them were repairs and redos; turns |
| `inputTokens`, `outputTokens`, `cacheReadTokens`, `cacheCreationTokens`, `costUsd` | as the selected agent reports them; Codex input includes cached input, and its dollar cost is unknown |
| `correct`, `broken`, `brokenFixed` | correct landings; landings that broke main, and how many of those tasks were later fixed |
| `conflicts`, `rejections`, `givenUp` | textual conflicts, rejections, tasks given up after `--max-recoveries` |
| `correctPerHour`, `correctPerUsd` | correct landings per hour of makespan, and per dollar |

In the per-condition rows, counts, times and costs are summed over the condition's runs, so the two rates are pooled.

If any agent run does not report dollar cost, `costUsd` and `correctPerUsd` stay `null` in both the run and its condition's pooled metrics. The CSV leaves these cells empty and the Markdown report shows `—`. Time and token metrics are still recorded.

```bash
target/release/mascc-bench live --dry-run --conditions none,none+ci,baseline,check      # how each condition runs; no model
env -i HOME="$HOME" PATH="$PATH" USER="$USER" TERM=xterm target/release/mascc-bench live \
  --conditions none,none+ci,baseline,check --repeat 2
```

**A first check** (2026-11-06; `haiku`, seed 1, only t4 and t5, the write-skew pair, 1 run each, $0.35 in total):

| | correct | broken | rejections | agent runs | makespan | cost |
|---|---|---|---|---|---|---|
| none | 2 | 1, then fixed by a redo | 0 | 3 | 35 s | $0.20 |
| none+ci | 2 | 0 | 1 (the tests failed on the merged result) | 3 | 55 s | $0.15 |

- Under `none`, t4's new caller of `f2_3` landed, then t5's signature change merged cleanly and broke main. It was reverted and redone.
- Under `none+ci`, the merge queue rejected t5, and a repair turn fixed the caller.

This only shows that the controls work. With two tasks and one run, the numbers say nothing about the effect of mascc.

## Fair comparison: mascc against no mascc (2026-11-06)

A comparison is fair only if the conditions differ in the thing we test and in nothing else.

**What is the same in every condition:** the generated repository, the tasks and their prompts, the agent and its model, the number of agents, the scheduler, and the recovery rules (rebase and repair, redo, the redo after a broken landing, `--max-recoveries`). Workspaces are created the same way: if the conditions include a control (`none` or `none+ci`), every condition must use `--workspaces git`, and the harness stops with an error otherwise.

**What is different (the treatment):** mascc's hooks, mascc's warnings in the agent's context, the landing check, and what a repair turn is told: mascc's findings, or the merge queue's test output under `none+ci`.

**How the harness keeps the rest equal:**
- **Measurements are off the clock.** After a rejection, the harness records main's commit and the branch tip. It merges and tests them (the "probe") only after the run has finished, so the answer is the same as at the moment of the rejection, but the time it takes is not in the makespan or the time to land. A landing's time is when main moved, before the ground-truth test run. The probe result is also no longer part of the repair prompt.
- **The order is counterbalanced.** Model latency changes during a day, and prompt caches warm up, so a fixed order favours the conditions that run later. The runs are grouped in blocks: one block is one repetition of one seed, with every condition once. If the number of blocks is a multiple of the number of conditions, the order rotates from block to block (a Latin square: each condition is in each position equally often). Otherwise each block gets its own order from a seeded shuffle. `runs.json` records each run's `block`, `position`, `startedAt` and `endedAt`, and the report shows `block` and `pos` per run.
- **The machine must be quiet.** Before each run, the harness checks the 1-minute load average (`--max-load`, default half the CPU count) and looks for other `claude` or `codex` processes and Node.js test runs (a process whose arguments have `--test`). Its own children and the processes that started it do not count. If the machine is busy, it waits up to `--wait-busy-min` minutes (default 10), then stops with a message that lists what is running. `--allow-busy` skips the check (for dry runs and tests only). Each run records the load average at its start and end (`loadStart`, `loadEnd`).
- **One agent per invocation** (`--agent claude` or `--agent codex`). Claude runs with a dollar budget and a short tool list, Codex with neither, and Codex reports no dollar cost. So the report compares conditions only within one agent and model. `--merge dirA,dirB --out dir` puts the results of several invocations in one report, with separate tables for each agent.
- **Paired seeds.** `--seeds 1,2,3` (or `--seed 1`) runs the same seeds in every condition. The headline leads with waste, awareness, adaptation, total cost, time until all tasks are correctly on main, and warnings delivered. Values are median (min–max) over seeds, with each seed's repetitions averaged first. Awareness times instead show median (min–max) over individual measured disruptor-first pairs. Each mascc condition has a paired difference against `none`: subtract within each shared seed, then show median (min–max) over those differences. For awareness differences, take each run's median over measured pairs before averaging repetitions and subtracting. Unknown measurements are omitted, not zero. The safety counts are totals over runs. `none+ci` is listed last as a merge-queue reference.
- **Versions.** Each run in `runs.json` records `versions`: the mascc done (with `-dirty` if the working tree had changes), the agent CLI's `--version`, the model, the bench (`mascc-bench (Rust)`), and the path and SHA-256 of the mascc executable (`masccBin`). Runs made with the TypeScript harness recorded the Node.js version instead.

A full comparison (prompts and run order first, then the paid runs; the dry run also shows the machine check):

```bash
target/release/mascc-bench live --dry-run --agent claude --conditions none,none+ci,baseline,check,warn+check --seeds 1,2,3 --repeat 2
env -i HOME="$HOME" PATH="$PATH" USER="$USER" TERM=xterm target/release/mascc-bench live \
  --agent claude --conditions none,none+ci,baseline,check,warn+check --seeds 1,2,3 --repeat 2 --model haiku
```

Here 2 repetitions × 3 seeds = 6 blocks of 5 conditions. 6 is not a multiple of 5, so each block is shuffled. With `--repeat 5` (15 blocks), the order would rotate.

### Workload settings: slow tests and weak tests

The default workload is the best case for a merge queue (`none+ci`): every function has a test, and the whole suite runs in about 50 ms. So the queue catches every write skew almost for free (the calibration of 2026-11-06 showed this). Real test suites are slower, and they miss some interactions between changes. Two settings model this. Each one is the same in every condition, so the comparison stays fair:

- **`--test-seconds <s>`** (default 0): every run of the visible suite takes about `s` seconds. `run_tests.py` sleeps that long, so the cost is the same wherever the suite runs: the agents' own test runs, the merge queue's run before each merge, and the landing check's checks. The harness's ground-truth check is a measurement, not part of anyone's work, so it does not pay this time. *Why it matters:* a merge queue tests every merge one after another, so slow tests make it slow. mascc's landing check does not run the tests.
- **`--coverage <f>`** (default 1): only a fraction `f` of the functions keep their test in the visible suite (`tests/`). Each `caller` task also asks for a test of its new function only with probability `f`. Without this, the new caller would always bring the test that catches the write skew. The choice uses a seeded PRNG that depends only on the seed, so every condition with the same seed has the same visible suite and the same prompts. *Why it matters:* a merge queue only catches the breaks that its tests see. With weaker tests, a landing can pass the visible suite and still break the oracle. It is then counted as **broken**, reverted and redone, as before. The redo prompt says that the repository's tests passed but a fuller suite failed. `brokenPassedVisible` counts these landings, per run and per condition.

Both settings take lists. Every combination is its own group of blocks, with the same seeds. The report has separate tables for each combination, because different settings are different workloads:

```bash
target/release/mascc-bench live --dry-run --conditions none,none+ci,check --seeds 1,2,3 --test-seconds 0,120 --coverage 1,0.5
env -i HOME="$HOME" PATH="$PATH" USER="$USER" TERM=xterm target/release/mascc-bench live \
  --agent claude --conditions none,none+ci,check --seeds 1,2,3 --test-seconds 0,120 --coverage 1,0.5 --model haiku
```

Here 4 settings × 3 seeds = 12 blocks of 3 conditions. 12 is a multiple of 3, so the order rotates. The dry run lists, for each coverage and seed, which functions keep their visible test and which new callers get none. `runs.json` records `testSeconds`, `coverage` and `visibleTests` for each run, and the report header shows both settings.

- **Agent time limits:** Claude Code stops a Bash command after 2 minutes by default. With `--test-seconds`, the harness raises that limit for Claude (`BASH_DEFAULT_TIMEOUT_MS` and `BASH_MAX_TIMEOUT_MS` = 1.25 × s + 60 s, at least 2 minutes). Codex sets its own command timeouts: check in a calibration that its test runs finish. `--timeout-min` must leave time for the test runs. For the `ci` condition, which lands through `mascc land`,, mascc's check timeout is raised above 10 minutes if the suite needs it.
- **Ground truth at the defaults:** the oracle reads `pkg/` only. If an agent breaks a visible test file but not the code (for example, it changes a function's signature but not its test), the old ground truth (the visible suite, before 2026-11-06) said broken, and the oracle says correct. The scripted agents of the tests and replay never do this.
- **Replay** (`mascc-bench sim`) accepts both settings, as single values. Replay agents don't run the tests, so `--test-seconds` only slows the `ci` condition.

## Wasted work and time to awareness: the long workload (2026-11-07)

**The question.** mascc's stig is concurrency control for agents that code in parallel. Its main promise is not the landing check (that is a backstop). Its promise is this: an agent that learns *early* about a change that conflicts with its work does not spend time and money on work that will be thrown away or redone. So we ask two things, with and without mascc:
- How much agent work (time, tokens, money) is wasted on changes that a concurrent change makes invalid?
- How early does each agent learn about the change that affects it?

The default live workload cannot answer this. Its tasks are one-shot edits of about 20 seconds and 7 tool calls, so a warning arrives when the work is nearly done. And the harness did not measure when an agent learned about a change. In the 2026-11-07 runs (the default live workload, Claude), redo and repair runs were about 15% of agent spending in every condition, and the 66–121 warnings in `warn+check` did not lower that share.

### The workload (`--workload long`)

The default workload stays the default, and it is unchanged (a test checks it byte for byte).

- **Repository.** Helper modules `pkg/h0.py … pkg/h<F-1>.py`, each with one function `h<n>(x)`. Each feature task owns `k` modules. Each of these modules has a function that calls the feature's helper, and a last function that calls nothing. Code added at the end of the module therefore never touches the helper call, so the two changes merge without a textual conflict.
- **Feature tasks** (`--features`, default 3). A feature task adds a function `feat<j>_<a>(x)` to each of its `k` modules (`--feature-modules`, default 5), one module at a time. Each new function calls the helper with its *current* parameters. The agent also adds a test for each new function and runs the tests after each module. This is minutes of work and many tool calls, so a warning can arrive in the middle of it and change what the agent does next.
- **Disruptor tasks** (`--disruptors`, default 2, at most one per feature). A disruptor makes a short change to the helper of one feature: it adds a required parameter (`param`), renames the helper (`rename`), or makes it return a pair (`return`). It also updates every call that is in its snapshot. Disruptors start at the same time as the features, so they land early in the features' work.
- **Known pairs.** A feature that is written against the old helper merges cleanly with the disruptor's change and then breaks main. So we know by construction which feature each disruptor affects. With the defaults, one feature has no disruptor: it shows the cost of the same work when nothing conflicts.
- **Seeded.** The seed alone decides which helper each feature uses, which features are disrupted, the kind of each change, and the constants. Every condition with the same seed gets the same workload and the same prompts.
- **Bringing main in.** Every prompt of this workload says that other agents work at the same time and that the agent may bring main into its directory with `git merge --autostash main`. Without this, an agent that is told "main changed `h0`" could not act on it. The sentence is the same in every condition. Claude's tool list gets `Bash(git merge:*)` for this workload only.
- **Ground truth.** The hidden oracle (as in the default workload) calls every function in `pkg/m*.py` and checks that it returns an int. A hidden goal check (`goals.py`, also outside the repository) checks at the end that each task's change is on main: the feature's functions exist, and the helper has its new form. A task whose goal is missing at the end is checked again where its own landing left main (`goalsAtLanding` in runs.json, and a log line): `true` means the goal held when it landed and a later landing removed it, a lost update; `false` means it was missing already, so the task's work was incomplete when it landed, which is the agent's miss and not mascc's. (The 2026-11-23 delay sweep's one missing feature, delay-claude warn+check seed 2, was the second kind: Claude's permission check denied t2's `cat >> pkg/m10.py <<'EOF' …; echo "exit=$?"`, `echo` being outside the allowlist, so `feat2_10` was never written, and the agent reported all five modules done.) Each Claude agent run keeps the tool calls its permission check denied (`permissionDenials` in `agentRuns`, from the result's `permission_denials`), and the log names them: in that sweep most Claude runs had some (a compound command with an unlisted program, or a shell variable the check can't read), usually retried in another form. Version 2 of the allowlist (“Claude's tool allowlist”) adds the harmless programs among them.
- With `--workload long`, `--agents` defaults to the number of tasks, so that every task starts at once. `--test-seconds` and `--coverage` work as in the default workload.

### What is measured

Each run records these in `runs.json`, and the report shows them per run, per condition and per pair. They are in addition to the existing metrics.

- **Wasted work, per task and in total** (`waste`, and the columns `wastedRuns`, `wastedS`, `wastedUsd`, `wastedInputTokens`, `wastedOutputTokens`). An *attempt* is one line of work in a fresh workspace: the first run, or a redo, together with the repair turns made on it. An agent run is wasted if its attempt never landed correctly (it was redone, it broke main and was reverted, it was given up, or the agent failed). Every repair turn is wasted too. The first run of an attempt that was repaired and then landed is not wasted, because its work is on main. These columns are also filled for the default workload.
- **Exposed share of the landed attempt** (`exposedTime`, `exposedCalls`). This is the share of the landed attempt's work that the agent did after the conflicting write and before it knew about it. *By time:* the overlap of the attempt's agent runs with the window from the disruptor's write to the moment the feature's agent was told, divided by the attempt's total agent time. *By tool calls:* the hook timeline (`call.ts_pre` in mascc's store) gives the time of each tool call in the attempt's workspace; the share is the calls in that window divided by all the attempt's calls. Calls exist only in conditions with mascc's hooks. Without mascc, only the time share is available. It is an estimate: a call made in the window was not necessarily affected by the change.
- **Time to awareness, for each known pair** (`pairs`). Times are in ms since the run's first agent start.
  - *The disruptor's write:* the harness watches the helper file in the disruptor's workspace (every 100 ms) and records the first change. It needs no hooks, so it is the same in every condition. *Its landing:* the moment main moved.
  - *The moment the feature's agent was told*, the first of these: a mascc **warning** delivered to it about a file the disruptor's landing changed (mascc's store records each delivery: `notification.delivered_at`), after the write; or, after the disruptor landed, a gate **rejection**, a merge-**queue** failure (`none+ci`), a textual **conflict**, or a landing that broke main, found by the **oracle**.
  - `fromWriteS` and `fromLandS` are the seconds from the write and from the landing. A negative `fromLandS` means the agent knew before the change landed (a warning about the uncommitted write). Without mascc, the harness knows only the integration events, and that is exactly the point.
  - `order`: if the feature lands before the disruptor, the disruptor is the one affected (it breaks the feature's new calls), and the pair is marked `feature-first`. These pairs are measured on their own (see "Feature-first pairs: the second lander" below).
- **Did the agent change course** (`notedBefore`, `adapted`, `mergedMain`). `notedBefore`: a warning came before the feature's first integration attempt. `adapted`: after the run, off the clock, the harness merges the feature's code *as it was at its first integration attempt* onto main as it was just after the disruptor landed. If the oracle and the feature's goal both pass, the agent had already fixed the affected calls before it integrated. `mergedMain`: that code already contained the disruptor's landing.
- **Total cost, tokens and time until every task is correctly on main** (`allCorrect`, `untilAllCorrectS`). `allCorrect` means that at the end the oracle passes on main and every task's change is there (for the default workload: every task landed or had nothing to change). Then `untilAllCorrectS` is the makespan. The total cost and tokens are the existing columns.
- Every integration attempt and its outcome (`integrations`), and every delivered warning with its task, time, kind, file and text (`warnings`), are in `runs.json`.

### Reading the live report

The headline shows wasted runs, agent seconds, dollars, and **wasted spending as a percentage of total spending** (`100 × wastedCostUsd / costUsd`, computed per run before averaging). Unknown cost, or zero total cost, gives an unknown share (`—`). It includes awareness from both the write and the landing, the number of known and aware pairs, and adapted and probed pairs. Only disruptor-first pairs enter the awareness and adaptation summary: feature-first pairs do not measure the feature learning about a change that already affects it. Unmeasured times and probes are excluded. Negative awareness from landing means the agent knew before the disruptor landed.

`adaptedPairs` counts probes that show the feature had adjusted before its first integration attempt; `probedPairs` is the measured denominator. `all correct runs` shows completed/measured runs, alongside the total number of runs. Time until all tasks are correct is unknown for incomplete runs; a summary based on successful runs must be read with this completion count. Cost includes all agent runs, including incomplete runs. The per-run and per-pair tables retain the underlying observations.

The **warnings table** measures the next product change: fewer noise warnings. For each mascc condition it counts each delivered entry in `warnings`, including repeat deliveries, and splits by recipient using that run's `pairs`:

- **Affected-task warnings:** the recipient's task ID equals a `feature` in a known pair, in either landing order.
- **Noise warnings:** all other recipients, including disruptors and features with no disruptor.
- **Per task:** divide each count by the total number of tasks across that condition's runs, including tasks with no warnings and tasks that needed retries. These are pooled delivery rates, not seed medians. The affected and noise rates add up to total warnings per task.

This is a recipient-based proxy for noise. It does not inspect the text or claim that every warning to a paired feature concerns its disruptor, or that every warning to another task is useless. A record without `warnings` has unknown delivery counts; one without `pairs` has an unknown split (as in older short-workload runs). The integration-safety table follows under **Backstop**, with correct and broken landings, conflicts, rejections, tasks given up, and off-clock rejection probes.

Rebuild a report from recorded runs, without starting agents, checking machine load or paying for a run:

```bash
target/release/mascc-bench report bench/results/<run>    # report.md again from runs.json
```

`mascc-bench report <dir>` (the same as `mascc-bench live --report <dir>`) reads only `<dir>/runs.json` and writes `<dir>/report.md`; `--out <dir>` writes the report elsewhere. It leaves `runs.json` and `results.csv` unchanged. `mascc-bench live --merge dirA,dirB --out dir` still combines saved runs and writes all three files. Reports keep agents, models, test settings, workload kinds and long-workload sizes in separate groups.

### Conditions, and a fix to the harness

Use `none` as the control and `warn` (mascc warnings, no landing check: integrate with `git merge`) as the primary mascc condition. `check` and `warn+check` measure the backstop; `none+ci` is a merge queue, for reference, listed last. The conditions and workloads are unchanged.

In production, warnings reach an agent in two ways. The harness now does both:
1. **A warning about another agent's uncommitted write.** mascc's hooks deliver it on the agent's next tool call. The harness already gave the agents mascc's hooks, so this path was already the same as in production.
2. **A warning when another agent's work lands.** With `mascc land`, the landing itself queues warnings for the other agents (`landing.warn`). With a plain `git merge`, production relies on `mascc setup --git-hooks`: its post-merge hook runs `mascc conflicts --all --warn`. **The harness did not install these git hooks, so under `warn` no agent was told when work landed.** It now installs them (the same hook text as `mascc setup --git-hooks`) in every condition with warnings (`warn`, `warn+check`). The hooks run with the environment of the git process, so during such a run the harness also sets `MASCC_HOME` (the run's store) and `MASCC_AUTO_SPAWN=off` for its own git commands. Before the rejection and adaptation probes, the hooks are removed, so the probes queue no warnings. A test checks that under `warn` a feature task gets a warning after the disruptor lands. With the hook installation commented out, the same test fails: no such warning arrives (checked by hand). This fix also applies to the default workload's `warn` and `warn+check` conditions, so their results before 2026-11-07 had fewer warnings than production would give.

Two smaller changes: a broken landing is now reverted to main's commit from before the landing (it was `HEAD~1`, which is wrong if a landing adds more than one commit), and the per-run console line shows the wasted work and each pair's awareness.

### Command

```bash
target/release/mascc-bench live --dry-run --workload long --conditions none,warn,check,warn+check,none+ci --seeds 1,2,3     # prompts, pairs, run order
env -i HOME="$HOME" PATH="$PATH" USER="$USER" TERM=xterm target/release/mascc-bench live \
  --workload long --conditions none,warn,check,warn+check,none+ci --seeds 1,2,3 --model haiku
```

Add `--features`, `--feature-modules` and `--disruptors` to change the sizes, and `--agent codex` to use Codex. Codex reports tokens but no dollar cost, so its `wastedUsd` and `costUsd` are unknown (`—`). Its wasted time and tokens are still counted. Codex has no tool allowlist, so it can run `git merge` without a change. **Codex's sandbox and git:** `git merge` writes into the main repository's git directory and into the workspace's own (`.git/worktrees/<name>`), and Codex's `workspace-write` sandbox lets it write neither (it keeps a workspace's own git directory read-only even inside a writable directory). Earlier runs were denied (`git merge --autostash main` failed: "Unable to create '…/.git/worktrees/wt-t2/ORIG_HEAD.lock': Operation not permitted"), so their Codex `warn` results mostly measure that failure. The harness now passes `--add-dir` for both directories (`git_writable_dirs` in crates/bench `live_agent.rs`), and the rest of the sandbox is unchanged. Each Codex run with transcripts gets `sandboxDenials` in runs.json: the git commands whose output has "Operation not permitted", "unable to lock" or "denied locking". The report flags a run with any at the top. `--report` fills them in for older results that kept transcripts. **Before a sweep, run a small Codex check and see that no run is flagged.** `MASCC_REAL_CODEX=1` runs a test (crates/bench/tests/live.rs, `real_codex_git_commit_succeeds_in_a_linked_workspace`) that commits in a linked worktree with the harness's sandbox arguments, with two short Codex runs.

### A first real check (2026-11-07)

The settings: `--workload long --conditions none,warn --seeds 1 --model haiku --features 2 --feature-modules 2 --disruptors 2`. That is 4 tasks, with both features disrupted (`t2` makes `h1` return a pair, which affects `t0`; `t3` adds a parameter to `h0`, which affects `t1`). It cost **$0.84** in total.

**The times are not valid.** Another long benchmark was running on the machine, so this check ran with `--allow-busy`. It is one seed, one run per condition, and `k = 2` (the feature tasks took 20–60 s, not minutes). It checks that the harness works. It does not measure the effect of mascc.

| | correct | broken | agent runs | cost | wasted runs | wasted time | wasted cost | told by | from the write | from the landing | adapted |
|---|---|---|---|---|---|---|---|---|---|---|---|
| none | 4/4 | 2 (both redone) | 6 | $0.34 | 2 | 57 s | $0.11 (32%) | oracle, oracle | 10.5 s, 21.3 s | +1.9 s, +13.6 s | no, no |
| warn | 4/4 | 0 | 4 | $0.50 | 0 | 0 s | $0 | warning, warning | 0.6 s, 0.0 s | −12.2 s, −12.9 s | yes, yes |

- **Without mascc,** both features were written against the old helper. They merged cleanly, broke main, were reverted, and were done again from the start. A third of the spending was wasted.
- **With warnings,** each feature's agent was told about the helper change within a second of the disruptor's uncommitted write, about 12 s before the change landed. Both had fixed their calls before they integrated. Nothing broke and nothing was redone, and only about 1% of the landed attempts' time came after the write and before the warning.
- **But `warn` cost more in total** ($0.50 against $0.34), because its agent runs were longer and more expensive. The features took 56–64 s against 22–34 s: they read the warnings, waited for the change to reach main, and brought it in. The disruptors cost about twice as much: 10 of the 21 warnings went to them, about the features' edits to files the disruptors also touch (for example "t0 just changed … lines you read" in `tests/test_m0.py`). Those warnings were noise for the disruptors. With `k = 2`, the work saved is small next to this overhead. Whether early awareness pays off needs the full sweep with `k = 5`, several seeds, and a quiet machine.
- This run was made before `mergedMain` existed, so its `runs.json` does not have it.

## Building on code that has not landed: `warn+uncommitted` and `--revise` (2026-11-08)

**The question.** With warnings, the affected agent learns about a change within seconds. But a warning only says *what* changed. In the Claude runs, the agents knew about 14 s before the change landed, and most of them waited for it to land before they went on. `mascc peek` lets an agent see the other agent's current code at once and build on it. mascc then makes this safe: it records what the agent built on, lands the two works in the right order, and warns the agent when that code changes again or is dropped. This section describes how the benchmark measures it, and a change made after the first runs (below: a warning counts as a peek).

### The condition `warn+uncommitted`

`warn+uncommitted` is `warn+check` (warnings and the landing check), plus two things:
- **The peek sentence.** A warning about a function the agent uses ends with "See their current code: `mascc peek h0`" (the policy has `warn.peek: true`).
- **The command.** The harness puts a `mascc` program on the agents' `PATH` (in the run directory; it runs this checkout's CLI). Claude's tool list gets `Bash(mascc peek:*)`. Codex has no tool list, so it needs no change.

The prompts are the same as in every other condition: they do not mention `mascc peek`. An agent learns about the command only from its warnings.

In all other conditions, the policy has `warn.peek: false`: no sentence, and no command. **One change applies to every condition:** since 2026-11-08, a warning about a definition the agent uses also shows the new code (the new signature, the new return statement if it changed, and a diff of up to 8 lines). Results from before 2026-11-08 had warnings without these lines.

**A change to the harness, for `warn+uncommitted` only.** The harness lands one task at a time, like a merge queue. In the other gated conditions it runs `mascc land --wait`, which keeps the queue until the landing is decided. A landing that waits for a peer would then also block the peer's own landing, so both would wait until `landing.contention.max_wait` (10 minutes). So under `warn+uncommitted`, a landing that is deferred (it waits for another work to land) gives up its place, and the harness tries it again every second. The other conditions are unchanged.

### What is measured

Each `warn+uncommitted` run records these in `runs.json` (`peek`), and the headline table shows them. Runs without mascc show `—`.
- `uncommittedReadsPerTask`: the `mascc peek` commands mascc recorded, divided by the number of tasks (per task in `peek.perTask`). `peek.warningPeeks` counts the warnings that counted as peeks (see below).
- `depsCommand` and `depsWarning`: how often an agent wrote code that uses a symbol it had seen in the other agent's unlanded code, by how it saw the code: with `mascc peek` (command), or in a warning that showed the code (warning). From then on its work depends on the other work. `peek.dependencies` is the total, `peek.dependenciesBySource` the split.
- `peerWaitsCommand`, `peerWaitsWarning` and `peerWaitS`: the landings that waited for the other work to land, by how the agent saw the code (a wait for code seen both ways counts in both; a wait with no peek behind it counts in neither), and the median wait in seconds. A wait's reason names the rule that held the landing; when that is another rule of the landing check (for example the resting rule, on the code a warning showed), the source comes from the task's dependencies. `peek.waits` has each wait, with its reason, its `source`, and how it ended (`landed`, `rejected`, …).
- `warnedChanged` and `warnedDropped`: the dependent tasks whose agent was warned that the other agent changed the symbol again since mascc showed it, or dropped its change.

Runs saved before the split have only `dependencies` and `peerWaits`. They are read as `command`: warnings did not count as peeks then.

### A warning counts as a peek (2026-11-08)

**What we saw.** In the first `warn+uncommitted` runs (2026-11-08, Claude and Codex Terra, build a83843e, `--revise 0.5`, 3 seeds), no agent ran `mascc peek`: 0 peeks in every run, Claude and Codex. Yet 56 of the 81 warnings delivered to Claude agents ended with "See their current code: `mascc peek …`". The warnings' own code lines (`Now:`, `Returns:`, `Diff:`) were enough for these small helpers, so the agents wrote their code from the warning. They built on unlanded code, and mascc did not know it: 0 dependencies, 0 waits for a peer, 0 "changed again" or "dropped" warnings. When a disruptor changed its helper a second time, work was wasted again: 1 to 3 wasted runs per seed, in both `warn+check` and `warn+uncommitted`. For example, in Claude seed 3 a feature that had been warned twice about `h1` landed before the disruptor, and the disruptor's landing then broke main and had to be redone.

**The change.** With `warn.peek: true` (only `warn+uncommitted` in the benchmark), a delivered warning that shows another agent's code for a symbol is recorded as a peek of that symbol, the same as `mascc peek <symbol>`, with `source: 'warning'`. Then the safety part of peek applies to code built from warnings too:
- if the agent then writes code that uses the symbol (a name on the lines it adds), its work depends on the other work, and its landing waits until the other work has landed;
- when the other agent changes the symbol again, the dependent agent is warned at its next tool call, with the new code ("changed h1 again since mascc showed it to you", then `Now:`, `Returns:`, `Diff:`). That warning is itself a peek of the new version, so the agent's fix depends on the version it fixed its code for;
- when the other work is dropped, the agent is warned.

A warning without code lines (about lines of a file) does not count. An agent that only reads a warning, or never uses the symbol, is never made to wait. The other conditions do not change: they have `warn.peek: false`.

A test (crates/bench/tests/peek.rs) replays a `--revise` pair with a scripted agent that never runs `mascc peek` and writes its calls from the warnings' `Now:` and `Returns:` lines. The order of events is: the disruptor's second change; the "changed again" warning, with the new code; the feature's fix; then the landings in dependency order (the feature waits for the disruptor, then lands). There is no broken landing, no rejection, and no redo.

### The option `--revise <p>`

With `--workload long --revise p` (a probability from 0 to 1; default 0), each disruptor *revises* its change with probability p. The choice is seeded: it depends only on the seed and the sizes, so every condition with the same seed gets the same disruptors. A revising disruptor's prompt asks for a second change, 20 seconds after the first one (it runs `python3 -c "import time; time.sleep(20)"`):
- after adding the parameter `scale`, it renames that parameter to `factor`;
- after renaming `h0` to `h0_v2`, it renames it again, to `h0_v3`;
- after making `h0` return a pair, it makes it return a dict, `{"value": value, "x": x}`.

This tests the warning for a second change: an agent that built on the first version must follow the second one. The hidden goal check accepts only the final version. With `--revise 0`, the workload and every prompt are exactly as before (a test checks this). `--dry-run` marks the revised pairs with `(revised)`.

### Command

```bash
target/release/mascc-bench live --dry-run --workload long --conditions none,warn+check,warn+uncommitted --revise 0.5 --seeds 1,2,3
env -i HOME="$HOME" PATH="$PATH" USER="$USER" TERM=xterm target/release/mascc-bench live \
  --workload long --conditions none,warn+check,warn+uncommitted --revise 0.5 --seeds 1,2,3 --model haiku
```

A test (crates/bench/tests/peek.rs) runs `warn+uncommitted` with a scripted agent through mascc's real hooks: the feature agent follows the peek sentence, builds on the disruptor's unlanded helper, is told when the helper is revised, and its landing waits until the disruptor's work has landed.

## mascc brings main in itself: `warn+sync` (2026-11-13)

**The question.** With warnings, the affected agent learns about a change within seconds. But then it still has to act: bring main into its workspace (`git merge --autostash main`), read the helper again, and fix its calls. Agents sometimes skipped the merge or did it late, and for Codex it used to fail in its sandbox. With `automation.refresh: auto`, mascc does the merge itself, after the agent's next tool call, when the merge is clean, and the warning then says what the agent must change ("your calls that still use the old version: pkg/m10.py:14"). Does the agent adapt sooner, and more often?

### The conditions

- `warn+sync` is `warn+check` (warnings and the landing check) with `automation.refresh: auto`.
- `warn+check` keeps `automation.refresh: advise`: the warning asks the agent to merge, as in every earlier run. All the other conditions also keep `advise` (or have no warnings at all), so their results stay comparable with earlier ones.

The prompts are the same in both: they allow `git merge --autostash main`. Under `warn+sync`, mascc's warning after the landing no longer mentions the merge; it says that main was merged in.

### What is measured

Each run with mascc records these in `runs.json`:
- `refresh.auto`: how many times mascc merged main into a workspace itself.
- `refresh.skipped`: how many times it considered a merge and did not, by reason, counted once per work and main tip: `not_relevant` (nothing that landed concerned the work), `no_change` (the workspace already had main; for example, the agent merged it itself), `not_clean` (the merge would conflict: the agent was told to merge itself, with the files), `in_progress_op` (a git operation, or another tool call, was running), `budget` (it would not finish within the hook's time), `failed` (a git step failed; the workspace was restored).
- `adaptFromLandMs`, for each known pair (`adaptS` in the report): the time from the disruptor's landing to the feature agent's first edit that calls the helper the new way (with the new argument, by its new name, or with `[0]`; with `--revise`, the revised version). — when there was no such edit, or for runs without mascc's hooks (the edits are read from mascc's store).

The report has a table "Refreshes by mascc", and an `adaptS` column in both awareness tables (the median over the disruptor-first pairs, and per pair). Compare `adaptS` and `adapted` between `warn+check` and `warn+sync`; `mergedMain` says whether the feature's code had main when it integrated (under `warn+sync`, usually because mascc merged it).

### Command

```bash
target/release/mascc-bench live --dry-run --workload long --conditions warn+check,warn+sync --seeds 1,2,3
env -i HOME="$HOME" PATH="$PATH" USER="$USER" TERM=xterm target/release/mascc-bench live \
  --workload long --conditions warn+check,warn+sync --seeds 1,2,3 --model haiku
```

A test (crates/bench/tests/live.rs) runs `warn+sync` with a scripted agent through mascc's real hooks. The agent never merges: after the disruptor lands, mascc merges main into the feature's workspace, the agent reads the helper again and rewrites its calls, and its first integration passes (`adapted`, `mergedMain`, an `adaptS` value, one refresh, no rejection). No paid runs have been made yet.

### In the sim, and in sandboxes (2026-11-26)

`mascc-bench sim --conditions warn+sync` runs the same condition with scripted agents (it is not in the sim's default list). Its `runs.json` has `sync` (`auto`, and `skipped` by reason, as in the live bench), and `report.md` a table "Syncs by mascc". `--refused` gives the scripted agents Claude Code's event shape: each call is a batch of one that a PostToolBatch ends, and each agent's first step is a shell command that Claude Code refuses after its hooks ran (PreToolUse, then only the PostToolBatch lists it; no PostToolUse). Real Claude Code runs have such calls ("A variable in this command can't be checked before it runs").

Why: in the gate runs of 2026-11-26, `sandbox-claude` under `warn+sync` had 0 merges by mascc, against 6 for worktrees and 3 for clones, and the agents merged main themselves. Codex in sandboxes did get merges. The cause was in the sandbox's hook (any clone of another machine): it counted a refused call as still running, so the merge it was to make waited for 10 minutes, and nothing was recorded. Fixed in mascc (spec/grpc.md "The forwarding process"). With `--workload long --skew 0,1.5 --seed 1 --repeat 3 --refused` (6 runs per kind):

| workspaces | mascc before the fix | after |
| --- | --- | --- |
| sandbox | 0 syncs, 22 not_relevant | 10 syncs, 22 not_relevant |
| worktree | 10 syncs, 22 not_relevant | 10 syncs, 22 not_relevant |
| clone | 10 syncs, 22 not_relevant | 10 syncs, 22 not_relevant |

Without `--refused`, every kind had 2 syncs in the same runs, before and after: the scripted agents of the sim had no call without a Post event.

```bash
target/release/mascc-bench sim --workspaces sandbox --conditions warn+sync --workload long --skew 0,1.5 --repeat 3 --refused
```

## What a warning costs (2026-11-26)

Since the envelope and the hunks (2026-11-26), a warning is several lines, built when the hook delivers it; the store's `message` holds only its sentence. Before this, the live bench counted only that sentence, so its *warning tokens/task* was too low, and it could not say whether Claude got the text.

- **mascc records what it printed.** At each delivery, mascc writes the size of what the hook printed into the notification (`detail_json.delivered`, spec/store.md): each warning's characters and tokens (its sentence, envelope and hunks), and, on the delivery's first warning, those of the whole text (the header and every line). A clone on another machine (a sandbox) reports the sizes of what its hook showed from its cache, and the coordinator records them in the same way.
- **The bench reads them.** Each note in `runs.json` has `deliveredChars`, `deliveredTokens` (its lines), `deliveryChars`, `deliveryTokens` (the whole delivery, on its first note) and `matched`: how the warning matched the work (`lines`: overlapping lines; `file`: the same file; `names`: a name the change has; `symbol`: a parsed symbol; null: a note about the work's own sync, checkpoint or landing). Claude and Codex alike: the sizes come from mascc's store, not from a transcript.
- **The report** has a table "What warnings cost, and how they matched": per condition, warnings, *tokens/task* and *tokens/warning* (what the hooks printed), *sentence tokens/warning* (what the old count saw), *in context*, and the warnings by match (*lines*, *file*, *names*, *symbol*, *other*). *warning tokens/task* in the relevance table uses the same delivered text.
- **In context for Claude**: see "In context" above (Claude's session file, kept with `--keep-transcripts`).

No paid runs have been made with this yet. A conformance test (crates/conformance `tests/notify.rs`, `a_delivered_warning_records_the_size_of_what_the_hook_printed`) checks that the recorded whole size is the hook's text, and `tests/machines.rs` the same for a clone of another machine.

## Feature-first pairs: the second lander (2026-11-14)

**The question.** In a *feature-first* pair the feature lands before the disruptor, so the disruptor is the affected one: its change of the helper breaks the feature's new calls. With warnings on, almost all remaining broken landings were of this kind. For example, in a Codex Terra run of 2026-11-08, `warn+check` seed 3: the feature t0 landed at 44.5 s with calls of `h1`; the disruptor t4 (it made `h1` return a pair) then landed, broke main, was redone, and landed at 100.9 s. Its pair shows `toldBy: never`: the disruptor never read the feature's files, so nothing warned it. mascc now warns the disruptor while both are unlanded and when the feature lands, and the landing check stops it (`breaks_callers`; see docs/concepts.md, "Calls are reads that last"). The existing awareness columns measure only the feature (disruptor-first pairs), so these runs need their own.

### What is measured

For each feature-first pair, `runs.json` has:
- `callersToldBy` and `callersToldMs`: when, and how, the disruptor first learned of the feature's new calls: `warning` (a mascc warning while both were unlanded: "calls h1 … (not landed yet) the old way"), `landed` (the warning when the feature landed: "main has a call of h1 that your change breaks"), `refresh` (mascc merged main into its workspace and listed "The calls to update"), `rejection` (the landing check stopped it with `breaks_callers`), `oracle` (its landing broke main), or null (never). Runs without mascc can only show `oracle`.
- `callersFromFeatureLandMs`: from the feature's landing to that moment. Negative: before the feature landed.
- `disruptorAdapted`: after the run, off the clock, the harness merges the disruptor's code *as it was at its first integration attempt after the feature landed* onto main as it was just after the feature landed (`refs/probes/featured/<feature>`). If the oracle and the disruptor's goal pass, it had updated the feature's calls before it integrated. null: not measured (its first integration was earlier).

Each run also has `brokenByOrder`: its broken landings, split into those of a disruptor in a feature-first pair, those of a feature in a disruptor-first pair, and all others.

The report has a table "Feature-first pairs: the disruptor and the feature's new calls": per condition, the number of feature-first pairs, how the disruptors were told (counts by kind), the median `fromFeatureLandS`, `adapted` (adapted/probed), and the broken landings by pair order; then one row per feature-first pair. Runs saved before 2026-11-14 show —. The backstop table's `wouldPass` still checks the landing check: a rejection by `breaks_callers` whose candidate would have passed the oracle counts there; it should be 0.

A test (crates/bench/tests/live.rs) replays a feature-first pair with scripted agents, under `warn+check` and `warn+sync`: the disruptor changes what the helper returns; the feature writes its calls the old way and lands first; the disruptor is warned while both are unlanded, then told the calls when the feature lands (under `warn+sync`, mascc merges main and lists them); it updates them and lands. No broken main, no rejection, no redo, `callersToldBy: warning`, `disruptorAdapted: true`. No paid runs have been made yet.

## Late news: `--delay` (2026-11-23)

**The question.** mascc will also serve agents that each work in their own sandbox, where news about another agent's change arrives seconds late. Does early awareness still pay off when the news is late, and where does it stop paying? Before building that setting, the bench measures it in today's one-clone setting by holding the news back.

### What `--delay` does

`--delay <seconds>` (for `sim` and `live`) runs every mascc call and hook of a run with mascc's test-only setting `MASCC_TEST_NEWS_DELAY_MS` (spec/hooks.md, section 7). With it, an agent learns about another agent's activity only once that activity is at least the delay old:
- **A warning about another agent's write** is delivered at the agent's first tool call after the write is the delay old. If the agent reads code that a peer changed long ago, the warning comes at once: the age is the write's, not the warning's.
- **A landing** by another agent: the warnings about it, and mascc's own merge of main into the workspace (`warn+sync`), wait until the landing is the delay old.
- **Every other queued warning** (findings after a merge, dirty reads) waits until it is the delay old.
- **A look at another agent's uncommitted code** (`mascc diff --uncommitted`) does not see a file the peer wrote less than the delay ago.

Never delayed: the agent's own news (its sync's text, its checkpoint notes, the answer of its own landing), the landing check itself (a landing is checked exactly as without the delay: late news can delay a warning, it can never let a broken landing through), write leases, and anything the agent does itself (`git merge main` sees the real main).

`--delay` takes a list (`--delay 0,1,5`). Each delay is crossed with the other settings, like `--skew` (sim) or `--test-seconds` and `--coverage` (live): every condition runs at every delay, with the same seeds. Without `--delay`, nothing changes.

### `live`

The agents, their hooks and the harness's mascc calls run with the delay; time is the wall clock. Each run in `runs.json` has `delayS`, `results.csv` has a `delayS` column, and each delay gets its own set of tables in `report.md` (the heading says `news delay N s`). With more than one delay, or a positive one, the report starts with a table **value against delay** for each agent, model and workload setting.

### `sim`

The scripted agents do react to a warning before they integrate, in one way: a task that adds a caller of a function learns the function's new signature from a warning, and before integrating it rechecks its call and fixes it (`--reaction adapt`, the default). A late warning arrives after that recheck, or after the integration. So the simulation can show the shape of the curve, at no model cost.

The simulation's steps take milliseconds, so with `--delay` it runs on a simulated clock (mascc's `MASCC_NOW`): every scripted tool call of an agent takes `--call-seconds` (default 10 s), so the clock moves `call-seconds / agents` per step. All the times in its delay table are on that clock. Its tasks are a handful of tool calls, much shorter than a real agent's, so the simulated curve shows *how* the value falls with delay, not *at which delay* a real agent stops benefiting: that needs the live sweep. `--delay` cannot be combined with `--trace`, which sets the clock itself.

### The table "value against delay"

One row per condition and delay:

| Column | live | sim |
|---|---|---|
| `awarenessS` | median (min–max) over affected pairs of `fromWriteS`: from the disruptor's first write to the feature agent's first knowledge of it | from the signature change to the warning that told the caller |
| `aware` | pairs told / known disruptor-first pairs | callers told / callers whose target a peer changed before they integrated |
| `adaptedBeforeIntegrating` | adapted pairs / probed pairs (the feature's first integration passes) | integrations whose call followed the warned signature / integrations of exposed callers |
| `wastedRuns`, `wastedS` | per run, as in the waste table | redone attempts per run; (work − tasks) × `--task-seconds` |
| `rejections`, `wouldPass` | landing-check rejections per run; rejections that would have passed / rejections probed | rejections per run; not measured (—) |
| `broken` | broken landings, summed | broken integrations, summed |
| `untilAllCorrectS` | median over the runs where every task ended correct (how many in parentheses) | the same, in simulated seconds |

`broken` must stay 0 under the landing check at every delay.

### The simulated curve (2026-11-23)

`sim --conditions warn,warn+check --skew 0.8,1.5 --seed 1 --repeat 3 --delay 0,0.1,1,2,5,10,30,60` (96 runs; `--call-seconds 10`, 4 agents, so 2.5 simulated seconds per step). The numbers:

| condition, skew | delays 0 to 10 s | 30 s | 60 s | at every delay |
|---|---|---|---|---|
| warn, 0.8 | awareness 16 s (12.5–20); aware 2/3, adapted 2/3 | aware 1/3, adapted 0/3 | 0/3, 0/3 | 2.33 wasted runs, 0 rejections, 0 broken, all correct in 2/3 runs |
| warn+check, 0.8 | awareness 12.5 s; aware 1/3, adapted 1/3 | 0/3, 0/3 | 0/3, 0/3 | 2.33 wasted runs, 1.67 rejections, 0 broken |
| warn and warn+check, 1.5 | no caller had its target changed by a peer before it integrated (0 pairs) | | | warn: 2.33 wasted runs; warn+check: 1.67 wasted runs, 1.67 rejections; 0 broken |

What it shows:
- The delay works as intended end to end: awareness and adaptation are unchanged while the delay is shorter than the gap between a peer's write and the caller's next steps, and drop to nothing once it is longer (here between 10 and 30 simulated seconds, a few steps).
- Broken integrations stay 0 at every delay with and without the landing check.
- **The simulation cannot show the value of awareness.** Only 3 caller–signature pairs occur in 12 runs at skew 0.8 (none at 1.5), and in those, adapting or not changed no outcome: the wasted runs and rejections come from textual conflicts and other findings, and are identical at every delay. Where the cliff falls depends on the assumed `--call-seconds` and on tasks of four or five tool calls, so it says nothing about real agents. The answer to the design question has to come from the live sweep.

### Commands

```bash
# the simulated curve (no model cost)
target/release/mascc-bench sim --conditions warn,warn+check --skew 0.8,1.5 --seed 1 --repeat 3 --delay 0,0.1,1,2,5,10,30,60
# the paid sweep: check it first with --dry-run, then run it on a quiet machine, once per agent
target/release/mascc-bench live --dry-run --agent claude --model haiku --workload long --conditions warn+check,warn+sync --revise 0.5 --seeds 1,2,3 --delay 0,0.1,1,2,5,10,30,60
env -i HOME="$HOME" PATH="$PATH" USER="$USER" TERM=xterm target/release/mascc-bench live \
  --agent claude --model haiku --workload long --conditions warn+check,warn+sync --revise 0.5 --seeds 1,2,3 --delay 0,0.1,1,2,5,10,30,60
env -i HOME="$HOME" PATH="$PATH" USER="$USER" TERM=xterm target/release/mascc-bench live \
  --agent codex --model gpt-6-luna --workload long --conditions warn+check,warn+sync --revise 0.5 --seeds 1,2,3 --delay 0,0.1,1,2,5,10,30,60
```

Each live sweep is 2 conditions × 8 delays × 3 seeds = 48 runs of the long workload.

## Between branches: `--workload branches` (2026-11-26)

**The question.** mascc splits coordination between branches into two levels. The inner level is many agents in worktrees of one clone, landing on one branch. That is what every other workload here measures. The outer level is people, each running an inner level, on branches of one shared repository, merged into main by pull request. Does mascc's branch coordination (`mascc branch publish|fetch|check`, worker branch-coord) help at that level, against git alone (today's practice)?

### The workload

- **People.** `--people` (default 2) simulated people share one bare remote. Each has its own clone and its own mascc state directory (its `MASCC_HOME`), and its own branch `feature/p<n>`, pushed. The host has one more clone, where branches are merged into main and the ground truth runs.
- **Tasks.** These are the long workload's features and disruptors, split between the people so that every known pair crosses branches: feature `j` goes to person `j mod N`, and its disruptor goes to the next person. The disruptor on `feature/p0` changes a helper that a feature on `feature/p1` uses. The defaults are 4 features × 3 modules and 2 disruptors, so each person has two features and one disruptor of the other's feature (`--features`, `--feature-modules`, `--disruptors`, `--revise` as in the long workload). By construction the two changes merge cleanly, and whichever branch reaches main second breaks it.
- **The inner level.** Each person runs agents in worktrees of its clone, one per task, all at once. They land on the person's branch: `mascc land --target feature/p<n>`, or a plain merge for the controls. The inner level is the same in both conditions (`--inner`, default `warn+check`).
- **Pushes and fetches.** Each person pushes its branch after each inner landing (`--push-every` rounds or `--push-interval` seconds to push at an interval instead) and fetches the others every `--fetch-every` rounds (sim, default 10) or `--fetch-interval` seconds (live, default 180).
- **The outer landing.** When a person's inner work is done, its branch is merged into main, in turn. If the merge conflicts, breaks main or is rejected, main is merged into the branch and one repair agent turn fixes the branch's tasks against main. Then the branch tries again, at most `--max-outer` (3) times.

### The conditions (between branches)

- `git`: git only. Fetches tell nobody anything. The branch is merged into main, and post-merge CI (the hidden oracle) finds a broken main, which is reverted. The person learns of the break from that failure.
- `mascc`: after each push, `mascc branch publish` (the branch's summary under `refs/mascc/obs/<branch>`). At each fetch, `mascc branch fetch`, whose news reaches the inner agents concerned at their next tool call (warnings of kind `branch`). The outer landing goes through `mascc branch check --target main` first. A rejection is probed off the clock: merged onto main, would the oracle and the goals have passed?

If the mascc under test has no `mascc branch` command, the `mascc` condition fails before any run, with a message that says so. `--dry-run` shows that failure too.

### What is measured (runs.json, results.csv, report.md's table "Between branches")

- per pair: `told` and `toldBeforeLanding` (the feature's agent got a warning about the other branch's change before its own branch landed into main), `order` (which branch reached main first: `disruptor-first` or `feature-first`), and `adapted` (the second branch's first outer landing landed correctly: it had adapted);
- `brokenMain` (outer merges that broke main), `outerRejections`, `rejectionsProbed` and `rejectionsWouldPass`, and `outerConflicts`;
- wasted work: the outer repairs. In the sim this is `fixSteps`, the tool calls of the repair agents (out of `steps`). In the live bench it is `wastedRuns`, `wastedS` and `wastedUsd`, the repair turns. Each person's inner record (`branches[i].inner`, the long workload's full live record) keeps its own inner waste;
- `allCorrect` and `untilAllCorrect`: every task's goal is on main and the oracle passes, and the time of the landing that made it so (sim: rounds; live: seconds since the start).

In the sim, each round gives one turn to each person's inner level, so rounds are its clock. The live bench runs the people's inner levels side by side, one `live_run` per person on its clone and branch. Each person's git hooks get its own `MASCC_HOME` from the run's `mascc` wrapper, not from the process's environment. A monitor thread pushes and fetches on the wall clock.

### The sim (2026-11-26)

Scripted agents, seeds 1–3, with a mascc built from branch-coord's commit 310b648 (`--bin`; today's main has no `mascc branch`).

With the defaults (3 modules per feature, a fetch every 10 rounds):

| condition | runs | all correct | pairs | told before landing | adapted before | broken main | outer rejections (would pass) | wasted (outer repairs) | until both correct (median) |
|---|---|---|---|---|---|---|---|---|---|
| git | 3 | 3/3 | 6 | 0 | 0/6 | 3 | 0 (0/0) | 39 of 249 tool calls | 34 rounds |
| mascc | 3 | 3/3 | 6 | 0 | 0/6 | 0 | 3 (0/3) | 39 of 249 tool calls | 34 rounds |

With `--feature-modules 5 --fetch-every 2` (news is fast against the length of a task, as minutes are against hours):

| condition | runs | all correct | pairs | told before landing | adapted before | broken main | outer rejections (would pass) | wasted (outer repairs) | until both correct (median) |
|---|---|---|---|---|---|---|---|---|---|
| git | 3 | 3/3 | 6 | 0 | 0/6 | 3 | 0 (0/0) | 51 of 381 tool calls | 37 rounds |
| mascc | 3 | 3/3 | 6 | 4 | 0/6 | 0 | 3 (0/3) | 51 of 381 tool calls | 37 rounds |

What it shows:
- **The outer check replaces a broken main.** Under `git`, the second branch to merge broke main in every run, and post-merge CI found it. Under `mascc`, `mascc branch check` rejected that branch instead, and each finding named the line, the helper and the other branch ("pkg/m3.py:14: feature/p1 uses `h0`, which feature/p0 (bench), landed on main in … changed in pkg/h0.py"). None of its 3 rejections would have passed. The repair costs the same in both conditions (one turn of the person's agent after merging main), so wasted work and time are equal. The only difference is main: broken for a while under `git`, never under `mascc`.
- **The news arrives, but only when fetches are frequent against the length of the work.** With a fetch every 10 rounds, the news about the other branch's change was queued (6–8 per run) after the feature agents had finished, so nobody received it. With a fetch every 2 rounds and longer features, 4 of 6 features' agents were told before their branch landed.
- **Being told did not let an agent adapt (0/6), and it cannot here.** The other branch's change reaches main only when that whole branch lands, and in this workload both branches finish at about the same time. A first version of the scripted reaction waited for the change to land, as an agent does for the inner level. It cost time (67 rounds against 37) and gained nothing. The agents now go on, and bring main in only once the change is there. Real agents decide for themselves, so the live runs are what will show whether early news changes anything between branches.


### Commands

```bash
# the sim (no model cost); the mascc condition needs a mascc with `mascc branch` (--bin, until branch-coord lands)
target/release/mascc-bench sim --workload branches --seed 1 --repeat 3
target/release/mascc-bench sim --workload branches --seed 1 --repeat 3 --fetch-every 2 --feature-modules 5
# the paid sweep: check it first with --dry-run, then run it on a quiet machine, once per agent
target/release/mascc-bench live --dry-run --workload branches --conditions git,mascc --revise 0.5 --seeds 1,2,3 --fetch-interval 30
env -i HOME="$HOME" PATH="$PATH" USER="$USER" TERM=xterm target/release/mascc-bench live --workload branches \
  --agent claude --model haiku --conditions git,mascc --revise 0.5 --seeds 1,2,3 --fetch-interval 30 --out bench/results/2026-11-26-branches-claude
env -i HOME="$HOME" PATH="$PATH" USER="$USER" TERM=xterm target/release/mascc-bench live --workload branches \
  --agent codex --model gpt-6-luna --conditions git,mascc --revise 0.5 --seeds 1,2,3 --fetch-interval 30 --out bench/results/2026-11-26-branches-codex
target/release/mascc-bench report bench/results/2026-11-26-branches-claude    # report.md again from runs.json
```

Each live sweep is 2 conditions × 3 seeds = 6 runs, each with 6 agent tasks over two people and up to 3 repair turns per branch. `--fetch-interval 30` stands in for "a few minutes" against tasks that take hours: these tasks take minutes. The tests (crates/bench/tests/branches.rs) run both conditions in the sim and in the live harness with scripted agents. They run the mascc condition through a stand-in for `mascc branch`, so they pass before branch-coord lands.

## Warnings on text files: `--workload text`, `--workload mixed` and `--relevance` (2026-11-25)

**The question.** mascc's warnings were shaped around functions in three languages. Agents also work on documentation and configuration, where one file depends on another by name: a page links to a heading of another page, and a page or a script uses a key of a settings file. When an agent renames that heading or key, the other agent's work breaks, though no function changed. mascc's direction: it warns about any text file, and the agent judges. This section adds a workload of such files, and an option that compares the ways mascc decides which changes to deliver (`warn.relevance`).

### The workload `text`

- **Repository.** One *area* per feature task (backups, logging, deployment, caching, authentication, metrics; the seed picks them). Each area has a page `docs/<area>.md` with a section that feature tasks link to (for example `## Backup schedule`, anchor `backup-schedule`), and a settings file `config/<area>.json` with a key they name (for example `retention_days`). `docs/index.md` links to each area's section and names its setting. `tools/config.py` reads a setting (`config.get("backups.retention_days")`), and `tools/summary.py` prints each area's. Each feature task owns `k` guide pages, `docs/guides/<area>-<i>.md`, which already link to the area's section and name its setting.
- **How files refer to each other.** A link is a Markdown link with the section's anchor (`[Backup schedule](../backups.md#backup-schedule)`). A setting is named in backticks as the settings file's name, a dot and the key path (`` `backups.retention_days` ``, a dot between nested keys too). Python reads it with `config.get("…")`. The repository's README.md says so.
- **The checker.** `check_docs.py` checks that every link's file and anchor exist, that every setting named in a page or read in Python exists, and that every settings file parses. The visible suite (`run_tests.py`) has one test file per page, settings file and tool, each running the checker on that file; `--coverage` keeps a seeded subset, as in the other workloads.
- **The hidden oracle.** The harness's own copy of the checker over every page, settings file and Python file, plus `tools/summary.py`. A goal check (`goals.py`, also outside the repository) checks each task's change: the feature's section is on each of its pages with a link to its area's page and its setting; the disruptor's heading or key has its new form, and the old one is gone.
- **Feature tasks** (`--features`, default 3). Add a section `## Feature <id>: <Area>` at the end of each of the feature's pages (`--feature-modules`, default 4), one page at a time. The section links to the area's section and names its setting, *as they are now*: the prompt says to read the area's page and settings file first. After each page, run the tests.
- **Disruptor tasks** (`--disruptors`, default 2, at most one per feature). One change to the area of one feature: rename the section's heading (`rename-heading`), restructure the section so its text moves under a new subsection (`split-section`: `## Backup schedule` becomes `## Schedules` with `### Daily backups`), rename the setting's key (`rename-key`), or move the key into a nested object (`nest-key`: `retention_days` becomes `retention.days`). Then update every existing reference in the repository: links, settings named in pages, and Python reads. This is what the long workload's disruptors do to calls.
- **Known pairs** as in the long workload: a feature written against the old heading or key merges cleanly with the disruptor's change and then breaks main (a link to an anchor that is gone, a setting that does not exist). `--revise p` makes a disruptor change its target a second time, 20 seconds later (the heading or key is renamed again, or the nested key is renamed); the goal check accepts only the final form.
- A test (crates/bench/tests/text.rs) checks, for both text workloads, seeds 1–3, and with and without `--revise`: the fresh repository passes its own tests, the checker and the oracle; for every pair, a feature written against the old form breaks the oracle once the disruptor's change is in, and the same feature written against the new form passes the oracle and every goal.

### The workload `mixed`

The long workload's Python modules and the text files in one repository (`--features` default 4, `--feature-modules` 3, `--disruptors` 3). The feature tasks are of three kinds, in a seeded order: one that calls a Python helper (as in `long`), one whose Python functions read a setting (`config.get("<area>.<key>")`), and docs features as in `text`. The disruptors are chosen in this order: first the features that read a setting from Python, then those that call a helper, then the docs features. So with the defaults every seed has one pair of each kind, and always the pair that **crosses** file types: a disruptor renames or nests a key in `config/<area>.json` (and updates the docs, the tools and the Python modules) while a Python task reads it. The oracle is the text oracle plus the long workload's (every function in `pkg/m*.py` returns an int).

### The option `--relevance`

`--relevance <modes>` (for `live` and `sim`) sets `warn.relevance` in the run's policy: which changes mascc delivers to an agent as warnings. The modes are mascc's names (today `lines` and `symbol`, the default; the `signals` work adds `names` and a new default, `auto`). A list is crossed with the other settings, like `--delay`: every condition runs with every mode, with the same seeds. Without `--relevance`, the policy does not set the key, as before.

The bench does not know the modes itself: before anything runs, it writes each mode into a policy in a scratch repository and runs `mascc policy validate` with the mascc under test. A mode that mascc does not know stops the command with mascc's own message, for example: `--relevance names: the mascc under test (target/release/mascc) does not accept this mode: warn.relevance: expected one of symbol, lines, got "names"`. `--dry-run` lists each mode as accepted or not. The no-mascc controls (`none`, `none+ci`) have no policy, so their runs are the same in every mode.

Each run records its mode: `relevance` in runs.json, a `relevance` column in results.csv (`sim`: per group), and report.md has a table **relevance**, per agent, model, workload and settings, with one row per condition and mode:

| Column | live | sim |
|---|---|---|
| `warnings/task` | warnings delivered (runs.json `notes`, repeats included) / all tasks | warning items in the hooks' context (`- [`) / all tasks |
| `noise share` | the share of those delivered to tasks that are not a feature in a known pair (disruptors, features nothing changes) | the same |
| `warning tokens/task` | characters of the warning text the hooks printed / 4, per task (no tokenizer): what mascc recorded at delivery (each warning's sentence, envelope and hunks, and each delivery's header); for runs with a mascc before 2026-11-26, the warning sentences alone | characters of the hooks' whole context / 4, per task |
| `adaptedBeforeIntegrating` | adapted pairs / probed pairs (as in the awareness tables) | disruptor-first pairs whose feature's first integration landed correctly / disruptor-first pairs |
| `wastedRuns`, `wastedS` | mean per run | redone attempts per run; (work − tasks) × `--task-seconds` |
| `rejections`, `wouldPass` | landing-check rejections per run; those that would have passed / those probed | the same: the sim now probes each rejection of these workloads (the branch merged onto main as it was, the oracle run, off the clock) |
| `broken` | broken landings, summed | broken integrations, summed |
| `allCorrect` | runs where every task ended correctly on main | runs where the oracle passed at the end and every task landed |
| `cost` | mean dollars per run (— for Codex) | agent work per run, in task units |

The rest of the report is the long workload's: wasted work, time to awareness per pair (the disruptor's "write" is its first change of the area's page or settings file), the warnings table, the backstop. With the text workloads, *adaptS* counts the feature's first edit that uses the new anchor or key path.

### The scripted agents, and what the sim can show

`mascc-bench sim --workload long|text|mixed` (with `--features`, `--feature-modules`, `--disruptors`, `--revise`) runs these workloads with scripted agents. As in `live`, `--agents` defaults to the number of tasks, so every task starts at once. The live bench's tests use the same scripted edits (crates/bench `text.rs`, `script`). The scripted agents do what the prompts say and no more:
- A **disruptor** reads its target file, makes its change, finds the references in its own workspace (its snapshot) and updates each one, reading the file first. A revising one waits three shell calls and changes the target again.
- A **feature** reads its target files once, then adds its section (or function and test) to each unit with the form it read.
- **Its reaction to a warning** is the one the scripted callers have in the default workload: it re-checks a link or a key after being told. When a delivered warning names its target (the area or helper's name: its page, its settings, its guides), it waits until that change is on main (at most 30 steps, reading the target meanwhile), brings main in (`git merge --autostash main`, as the prompts allow), reads the target again and rewrites its references. It does not read the warning's diff, and it does not look at the other agent's uncommitted work. After a rejection with `--recovery repair`, it does the same.

What the sim can show: whether a warning reaches the feature at all, under each mode and condition; how many warnings go to whom, and how long they are (the noise and token columns); whether the landing check stops a stale page or setting, and whether its rejections were right (they are probed); and broken landings. It shows the *mechanics* of each mode on these files.

What it cannot show: whether a real agent reads a warning about a renamed heading and acts on it, how much reading noise costs a real agent, or how long real tasks take. Its tasks are a few tool calls and its reaction is fixed, so its wasted work only says whether the warning arrived in time. That needs the paid runs below.

### Findings so far (simulated and scripted, 2026-11-25)

`sim --workload text|mixed --conditions baseline,warn,check,warn+check --skew 0 --seed 1 --repeat 3`, with `--relevance lines,symbol` in worktrees, and again in clones (`--workspaces clone`, mascc's default relevance). The sim's landing check reads with `landing.reads: snapshot` (its default).

**Text** (2 pairs per run, 6 in all):

| condition | warnings/task | noise share | warning tokens/task | adapted | rejections (would pass) | broken | all correct |
|---|---|---|---|---|---|---|---|
| baseline | 0 | — | 0 | 0/6 | 0 | 6 | 0/3 |
| warn | 4.8 | 35% | 347 | 6/6 | 0 | 0 | 3/3 |
| check | 0 | — | 0 | 0/6 | 6 (0) | 0 | 3/3 |
| warn+check | 4.0 | 32% | 307 | 6/6 | 0 | 0 | 3/3 |

- Without warnings, every feature was written against the old heading or key and broke main. With warnings, every feature's agent was told, brought main in, fixed its links or settings and landed at the first try.
- The landing check stops a stale page: it rejected all 6 features (`stale_read` on the area's page and on the guide pages the disruptor had updated), none of which would have passed, and the redos landed. That costs a redo per pair (2 wasted runs per run), which the warnings avoid.
- `lines` and `symbol` give the same numbers on these files. There is no parser for Markdown or JSON, so `symbol` decides by lines there. The comparison that matters here is with `names` and the new default, once they exist.
- A third of the warnings (32–35%) go to tasks outside the known pairs: all of them to the disruptors. The feature that nothing changes gets none.

**Mixed** (3 pairs per run: the crossing one, a Python helper one, a docs one):

| condition | relevance | warnings/task | noise share | warning tokens/task | adapted | rejections (would pass) | broken | all correct |
|---|---|---|---|---|---|---|---|---|
| baseline | | 0 | — | 0 | 0/5 | 0 | 9 | 0/3 |
| warn | lines | 3.5 | 41% | 246 | 8/8 | 0 | 1 | 2/3 |
| warn | symbol | 3.0 | 33% | 259 | 8/8 | 0 | 1 | 2/3 |
| check | | 0 | — | 0 | 0/5 | 6 (0) | 3 | 0/3 |
| warn+check | lines | 3.2 | 42% | 235 | 8/8 | 1 (0) | 0 | 3/3 |
| warn+check | symbol | 2.7 | 34% | 250 | 8/8 | 1 (0) | 0 | 3/3 |

- The crossing pair works like the others: when its disruptor lands first, the Python feature is told about the key change in config/<area>.json, brings main in and reads the setting by its new key.
- `symbol` delivers fewer warnings than `lines` here (3.0 against 3.5 per task under warn), all on the Python files; its warnings are longer (they show code), so the tokens per task are about the same.
- **What the landing check does not see.** Under `check`, each run had one broken landing, though the check was on: a disruptor landed *after* its feature (feature-first) and changed a setting or a section the feature's landed work uses: the crossing pair in seeds 1 and 2 (the Python feature reads `config.get("backups.retention_days")`, and the disruptor nested the key), the docs pair in seed 3 (a link to the restructured section). Those uses are a string in Python and a link in Markdown, which no landing rule reads. By design, mascc warns about such files and does not block them. The same feature-first pair with a Python helper *is* stopped ("your change breaks calls on main"). With warnings the agents got there first: `warn+check` had no broken landing.
- Under `warn` alone, the one break is that feature-first Python helper pair (seed 3): the scripted disruptor does not react to warnings, so nothing stops it. `warn+check` stops it.

**The landing check and the agent's own merge (`landing.reads: read-committed`).** The live bench always uses `landing.reads: read-committed`. With it, the check rejects a docs feature that *had* adapted: the sim with `--reads read-committed` (text, warn+check, seed 1) rejected both features (`stale_read`), and both rejections would have passed; the live test with a scripted agent shows the same three times in a row ("docs/guides/metrics-1.md: you read L1-8 at 01ac083 (before a sync); main has since changed L3"). The agent had read the page before it brought main in, and read it again after, but the check still counts the first read. On Python files the same pattern passes, because the check decides by symbols there. Expect the paid `warn+check` runs of the text workloads to show these rejections in `wouldPass`, until mascc counts a read made again after the agent's sync.

**Clones.** In clones every run had the same outcome as in worktrees, once a harness bug was fixed: a landing that broke main was reverted in the main checkout only, not on the clones' shared remote, so the redos in clones started from the broken commit (fixed for `sim` and `live`, 2026-11-25; a test compares the two).

### Commands

```bash
# the simulated runs (no model cost)
target/release/mascc-bench sim --workload text --conditions baseline,warn,check,warn+check --skew 0 --seed 1 --repeat 3 --relevance lines,symbol
target/release/mascc-bench sim --workload mixed --conditions baseline,warn,check,warn+check --skew 0 --seed 1 --repeat 3 --workspaces clone
# the paid sweep: check it first with --dry-run (it lists the prompts, the pairs, the order, and which modes the mascc
# under test accepts), then run it on a quiet machine, once per agent and workload
target/release/mascc-bench live --dry-run --agent claude --model haiku --workload text --conditions warn+check --revise 0.5 --seeds 1,2,3 --relevance lines,names,symbol,auto
env -i HOME="$HOME" PATH="$PATH" USER="$USER" TERM=xterm target/release/mascc-bench live \
  --agent claude --model haiku --workload text --conditions warn+check --revise 0.5 --seeds 1,2,3 --relevance lines,names,symbol,auto
env -i HOME="$HOME" PATH="$PATH" USER="$USER" TERM=xterm target/release/mascc-bench live \
  --agent claude --model haiku --workload mixed --conditions warn+check --revise 0.5 --seeds 1,2,3 --relevance lines,names,symbol,auto
env -i HOME="$HOME" PATH="$PATH" USER="$USER" TERM=xterm target/release/mascc-bench live \
  --agent codex --model gpt-6-luna --workload text --conditions warn+check --revise 0.5 --seeds 1,2,3 --relevance lines,names,symbol,auto
env -i HOME="$HOME" PATH="$PATH" USER="$USER" TERM=xterm target/release/mascc-bench live \
  --agent codex --model gpt-6-luna --workload mixed --conditions warn+check --revise 0.5 --seeds 1,2,3 --relevance lines,names,symbol,auto
```

Each paid command is 1 condition × 4 modes × 3 seeds = 12 runs: 5 agents per run for `text`, 7 for `mixed`. `names` and `auto` exist only once the `signals` work has landed; until then, these commands stop before any agent starts and say so (run them with `--relevance lines,symbol` meanwhile). The seeds give these pairs (disruptor → feature; the same for both agents):

| workload | seed 1 | seed 2 | seed 3 |
|---|---|---|---|
| text | t3 nest-key cache → t1; t4 rename-heading backups → t0 | t3 nest-key (revised) cache → t2; t4 rename-key (revised) metrics → t1 | t3 rename-key (revised) auth → t0; t4 rename-heading (revised) deploy → t2 |
| mixed | t4 nest-key backups → t2 (crossing); t5 rename h0 → t1; t6 nest-key auth → t0 | t4 nest-key (revised) backups → t1 (crossing); t5 param h0 → t3; t6 rename-heading (revised) auth → t0 | t4 nest-key (revised) logging → t0 (crossing); t5 return (revised) h0 → t1; t6 split-section (revised) metrics → t3 |

## Body-only changes of called functions (2026-11-03)

Since the live pilot, a stale read whose only dependence is on the *body* of a function the change calls is medium, so it doesn't block. Signature changes, new definitions, and symbols the change modifies itself stay high. This is consistent with the rest of the landing check: write skew and reads from before a rebase also look only at signatures. The old rule is `landing.stale_reads: "symbol-strict"`.

Replay re-check: per-read landing check, stall, 6 runs per cell.
- **Per-task:** rejections fell 26 → 15 under `check` and 17 → 14 under `warn+check`. The comparison is against the 2026-10-30 sweep, which predates the Nov 2 fixes, so it mixes both.
- **Long-lived, `--land-every 2`:** 27 → 24 and 23 → 23, against 2026-11-02, so this isolates the change.
- **Safety:** 0 broken in 48 runs, every committed history serializable.
- **Throughput:** up to +5% (per-task `check`+`redo`), otherwise within noise.
- **Caveat:** this workload's body changes never break callers, so replay can't show the risk of the demotion. Only a workload whose functions change behaviour, with tests that check behaviour, can. That's part of the case for a real repository in Experiment B.

## The v3 resting checker against ground truth (2026-11-03)

v3 plan step 2: `mascc history --reads read-set` checks committed work against the resting rule and the interface-write rule; `--txn-policy checkpoint` makes each commit its own micro-transaction. `--read-version` runs it in two places:
- on every landing that broke main, just before the sim reverts it (*sensitivity*: is each broken landing flagged?);
- on the committed history at the end (*specificity*: runs with the landing check should have 0 violations).

The sweep used per-read gating with stall, 3 skews, 2 seeds, both recoveries, 72 runs per mode.

| | per-task | long-lived, `--land-every 2` |
|---|---|---|
| broken baseline landings flagged before revert | 2 / 2 | 4 / 4 (8 tasks) |
| violations in committed work: branch policy | 0 | 0 |
| violations in committed work: checkpoint policy | 0 | 0 |
| runs with the landing check serializable under the resting checker | 24 / 24 | 24 / 24 |

The first passes weren't clean. Each problem had a clear cause, and each was fixed with a regression test:
- **Missing rule.** The first ground-truth test missed a reverse write skew: a signature change that landed over a caller added concurrently. The resting rule alone doesn't cover it, so the spec gained its dual, the interface-write rule.
- **Two false positives in runs with the landing check:**
  - A warning about another agent's edit elsewhere in a file counted as the reader's latest view of every function in it. A warning now observes only interfaces its sender changed.
  - Two agents making the same signature change counted as an interface write against each other's callers. Only interfaces the landing changes on the target count now.
- **One missed broken landing (long-lived), from two bugs:**
  - A clean `git rebase` leaves only "rebase (finish)" in the branch reflog. So the transaction never looked committed, and wasn't checked.
  - Its change was measured from before the rebase, so main's signature change looked like its own. A merged transaction's change now starts at the merge's first parent.
- **One false positive under the checkpoint policy.** A checkpoint's stale call, repaired by a later checkpoint of the same landing, was flagged although it never reached main. Only lines that survive into the landing are judged now.

`MASCC_BENCH_DUMP_MISSES=1` and `MASCC_BENCH_STOP_ON_MISS=1` record, or stop at, any broken landing the checker doesn't flag.

Caveat: specificity is measured on histories with the landing check. The landing check rejects most of what the checker would flag, so few lines are near the boundary. The step 3 sweep below is the harder test: there the checker's rule is the landing check.

## The v3 landing check: `landing.reads: "resting"` (2026-11-03)

v3 plan step 3: `mascc land` enforces the resting rule.
- **During validation,** it checks each changed line against the interfaces the line rests on.
- **On the candidate,** it checks each interface change against the concurrent uses it would break (the interface-write rule).
- It replaces `stale_read`, `write_skew` and `dirty_read`; `ww`, phantoms and breaches stay.
- A rejection names the line, the interface it rests on, and the target's interface.
- A line resting only on a still-open sender's uncommitted change stalls, as dirty reads do.

The comparison uses the same 48 runs with the landing check as the per-read sweep above (same seeds, stall):

| | per-read landing check | resting landing check |
|---|---|---|
| broken | 0 | 0 |
| rejections, per-task (check / warn+check × redo / repair) | 8, 8, 7, 6 | 8, 8, 7, 6 |
| rejections, long-lived `--land-every 2` | 12, 12, 12, 11 | 12, 12, 11, 11 |
| correct tasks | identical | identical |
| committed histories serializable (resting checker) | 48 / 48 | 48 / 48 |

What the numbers mean:
- **Safety.** Both gates hold at 0 broken.
- **The one difference** is a v2 false positive the resting landing check avoids. Per-read rejected a branch a second time for a `stale_read` of `f3_3`, a function the branch itself was changing. The resting rule doesn't count symbols the change modifies itself.
- **A cost the sweep found and fixed.** The resting check first ran only on the candidate, so a branch with both a `ww` conflict and a stale use was rejected twice: first for the `ww`, then for the line. The primary rule now also runs at validation, so one rejection reports both.
- **Why so little else changed.** Most of this workload's semantic conflicts are also textual or `ww` conflicts. Both gates reject those the same way.
  - The cases the resting rule decides differently are rare here: a body-only change, a symbol the branch changes itself, a warning about another part of the file, a re-read that clears only later lines.
  - A workload built around those cases, or the live pilot, would separate the two gates more.
- **Default.** `landing.reads` stays `"snapshot"` until the resting landing check has run against live agents.

## Maximal landable sets (2026-11-03/04)

`landing.scope: "maximal"` (v3 plan step 4) builds the largest landable set of a blocked branch's checkpoints, one at a time on the candidate. Dependence is decided by two tests, not by selective landing's shared-file and shared-name closure:
- whether a checkpoint cherry-picks without the held ones;
- whether it's valid on what's been picked so far: the resting rule and the interface-write rule, scoped to the checkpoint.

If the checks fail, the last kept checkpoint is grouped with its held successors. Declared groups (`Mascc-Group:` trailer) are held as a whole.

The comparison: long-lived, `--land-every 4`, stall, 3 skews × 2 seeds, same seeds throughout.

| | tasks kept by partial landings | correct | projected/h |
|---|---|---|---|
| check, redo | 10 → 12 → 12 | 67 → 67 → 67 | 23.3 → **24.3** → 24.3 |
| check, repair | 9 → **14** → 14 | 64 → 65 → 65 | 22.9 → **24.1** → 24.1 |
| warn+check, redo | 10 → 12 → 12 | 67 → 67 → 67 | 23.1 → 23.9 → 24.0 |
| warn+check, repair | 9 → **14** → 14 | 64 → 65 → 65 | 22.7 → 23.7 → 23.7 |

Each cell reads selective (per-read landing check) → maximal (per-read landing check) → maximal (resting landing check).

- **More of a blocked branch lands.** Partial landings kept 20–55% more tasks, and throughput rose 3–5%. These are the checkpoints the old closure held only because they shared a file or a name with a held one, such as a caller of a function whose *body* the held one changed.
- **Safety:** in the final runs, 0 broken in 96 runs. Every committed history is serializable, and the resting checker finds 0 violations.
- **The first maximal sweep found two bugs, each now fixed with a regression test:**
  - **Under per-read,** `warn+check` lost 2 tasks in a cell. The cause was a dirty read of a sender's *aborted* attempt, which the landing check rejected even though the sender was redoing the work in the same workspace. Now the landing check waits for the sender's continuation: its task's retry, or the next transaction on the same workspace and branch. The wait is bounded by `reservation_grace` and ends on `mascc drop --release`.
  - **Under the resting landing check,** main broke twice per cell: a signature change landed over callers another agent had just landed. The interface-write rule hadn't run:
    - on cherry-picked candidates, the merge-base of the candidate's parents *is* the target, so the rule saw no concurrent work;
    - and it didn't run per checkpoint.

    It now takes the branch's merge-base and the target tip explicitly.
- Group inference didn't fire in this workload: its checks never fail on a partial candidate. The unit tests cover it.

## Adding a live-agent condition (Experiment B)

`scripts/e2e-demo.sh` and `scripts/e2e-notify.sh` are single-scenario prototypes: real `claude -p` agents in workspaces with mascc hooks, followed by `land --all`, `history` and `metrics`. To scale them into conditions:
1. Turn each workload task into a natural-language prompt (`signature f2_3` becomes "add a required parameter … and update callers").
2. Run N agents in parallel with `--settings $(mascc setup --print)`, with a fixed model, budget and timeout.
3. Integrate per condition, as `mascc-bench sim` does.
4. Read token use from the transcripts.

Run outside the sandbox with a clean environment (`env -i HOME PATH USER`) so the nested CLI uses the user's own login.
