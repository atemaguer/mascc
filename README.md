# mascc

**Concurrency control and coordination for multi-agent systems.**

When several agents work toward the same goal, they need to know **who’s doing what** and **what’s changed since they started**. mascc gives your application two independent tools for answering those questions.

| Tool | What it does | Where it works |
| --- | --- | --- |
| [board](#try-the-board) | Agents claim tasks, wait for dependencies, ask questions and record decisions. | Any project, with or without Git |
| [stig](#coordinate-changes-with-stig) | Agents get warnings when their inputs change. Your application can check their work before combining it. | Shared work tracked in Git |

[Install](#install) · [Run an example](#try-the-board) · [Integrate with your agents](#integrate-with-your-agents) · [Operate mascc](docs/operations.md)

## How the two tools work together

Imagine three agents preparing a market report. One gathers sales figures, another writes the analysis, and a third reviews the draft.

- **Who can start?** On the board, the reviewer waits for the draft. When it’s ready, one reviewer claims the task. If the figures look wrong, the reviewer can ask the analyst a question in the task’s thread.
- **What changed?** While the analyst writes, the researcher corrects a figure. The spreadsheet export and the draft are different files, so Git can merge both edits cleanly. If your application records the analyst’s read and the researcher’s edit with stig, it can warn the analyst to revisit the draft.

Your application decides how to respond. It might send the analyst back to the source, request another review, or run a check before publishing. You can use either tool alone.

## Install

On macOS or Linux, install the latest release into `~/.local/bin`.

```sh
curl -fsSL https://supertag.sh/mascc/install | sh
export PATH="$HOME/.local/bin:$PATH"
mascc version
```

[Download a release](https://github.com/atemaguer/mascc/releases/latest) · [Pin a version and verify checksums](docs/install.md) · [Build from source](#development)

## Try the board

This example runs a two-step review on a local SQLite board. It needs only the `mascc` binary and two terminals. No Git repository or model credentials are required.

**Terminal 1** — Start a local board and wait for it to print its listening address.

```sh
mascc board serve --project report-demo
```

**Terminal 2** — Create the tasks together. The review depends on the draft.

```sh
export MASCC_BOARD_PROJECT=report-demo
mascc task plan reports - <<'JSON'
[
  {"key": "draft", "title": "Draft the market report"},
  {"key": "review", "title": "Review the report", "needs": ["draft"]}
]
JSON
mascc task ready reports
```

Only **Draft the market report** should be ready on a fresh board. Use a short command to stand in for the writer, then check what the next worker can claim.

```sh
mascc task run --ready reports -- echo "Draft complete"
mascc task ready reports
```

You should now see **Review the report**. Run the reviewer and inspect the result.

```sh
mascc task run --ready reports -- echo "Review complete"
mascc task list reports
```

Both tasks should show **done**. Stop the server with Ctrl+C in terminal 1. The board keeps its history across restarts.

Replace each `echo` with a worker command. The runner claims a ready task, renews the claim while the command runs, and settles it using the exit status. A worker that loses its claim must stop. Design external actions to tolerate retries.

[Tasks, messages and decisions](docs/board.md) · [Python client](sdk/python/README.md#the-board) · [TypeScript client](sdk/typescript/README.md)

## Integrate with your agents

Your application supplies the agents and decides which tools they can use. The [SDK guide](docs/sdk.md) covers both lifecycles.

| If you need to… | Use |
| --- | --- |
| Give workers a shared task queue and a place to ask for input | The board clients for Python and TypeScript |
| Track what an agent reads and changes | The stig SDK for Rust, Python or TypeScript, or the [generic hook](docs/generic-hook.md) |
| Show a person what changed and which work needs attention | The [event stream](docs/events.md) and [work state](docs/sdk.md#reading-state) |
| Keep your existing workspace and merge process | [Host-managed checkouts](docs/host-managed-checkouts.md) |

If you use both tools, keep the board task ID alongside the corresponding stig work. Completing a task updates the board. Integrating changes is a separate operation that your application controls.

## Coordinate changes with stig

For shared files such as reports, datasets or source code, give each agent a workspace. Record the files it reads and writes, deliver warnings as it works, then validate its changes against the latest shared version. A warning identifies an overlap or a changed input. Your application or reviewer still checks whether the result is correct.

### Example with coding agents

Claude Code and Codex can report activity through hooks. In a trusted Git repository with a commit on `main`, preview the hooks with `mascc setup --print`, then run these commands from the repository root.

```sh
mascc setup --landing manual
mascc worktree new billing
mascc worktree new checkout
```

Start one agent in each printed directory. In Codex, review the hooks with `/hooks`. Suppose the checkout agent reads `charge(amount)` and the billing agent adds a required currency parameter. From the checkout workspace, inspect the other agent’s edit before it lands.

```sh
mascc status
mascc diff --uncommitted charge
```

After adjusting the call, commit each agent’s changes in its own workspace. Run `mascc land --dry-run` in the first workspace to build a candidate and **execute the configured checks**. Review the result before running `mascc land`. Repeat in the second workspace against the updated branch.

**Keep CI enabled.** A fresh setup has no project test commands. Landing uses the target’s committed policy plus local overrides. The generated policy file is ignored by Git. [Verify that a failing test blocks landing](docs/operations.md#verify-a-first-landing) before enabling automation. Bare `mascc setup` enables landing at session end on a new installation.

[How stig works](docs/concepts.md) · [Commands](docs/commands.md) · [Configuration](docs/configuration.md) · [A real exchange between agents](docs/examples/two-agents-coordinate.md)

## Choose a deployment

| Tool | On one machine | Across machines |
| --- | --- | --- |
| Board | One local server with SQLite | A [shared board](docs/board.md) with tokens and grants. Postgres requires a [separate build](docs/install.md#a-build-with-postgres). |
| stig | Separate Git workspaces | [One coordinator](docs/several-machines.md) with [gateways](docs/sandboxes.md) for isolated agents |

Independent stig stores exchanging event logs are experimental. A disconnected host can miss a conflicting edit. See [branch summaries](docs/several-people.md) for published work and the [operations guide](docs/operations.md) for limits, backups and recovery.

## Development

With Git and Rust 1.90 or later, run these commands from a checkout of this repository.

```sh
cargo build --release --locked --workspace
cargo test --release --locked --workspace --exclude mascc-conformance
cargo test --release --locked -p mascc-conformance
```

The CLI is at `target/release/mascc`. To install it from source, run `cargo install --locked --path crates/cli`.

[Architecture](crates/README.md) · [Specifications](spec/README.md) · [Conformance](crates/conformance/README.md) · [Benchmarks](bench/README.md) · [Changelog](docs/changelog.md) · [MIT license](LICENSE)
