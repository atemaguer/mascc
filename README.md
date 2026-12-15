# mascc

**Run coding agents in parallel and catch conflicts before their changes land.**

Alice changes `charge(amount)` to `charge(amount, currency)`. Bob adds a call to `charge(total)` in another file. Git merges both branches cleanly. The next payment fails.

mascc can warn Bob while he’s still working. He can inspect Alice’s change, update the call, and test both changes together before the second change reaches the shared branch.

[Install](#install) · [Try it with Claude Code or Codex](#get-started-with-stig) · [Run a task](#try-the-board) · [Build an integration](docs/sdk.md)

## Which tool do I need?

One binary includes two independent tools. Use either on its own or combine them in your application.

| What you want to do | Start with |
| --- | --- |
| Give each agent a Git workspace, warn it when a dependency changes, and check its work before merging | [stig](#get-started-with-stig) |
| Assign work, keep two workers from claiming the same task, or ask someone for a decision | [board](#try-the-board) |

## Install

On macOS or Linux, install the latest release into `~/.local/bin`.

```sh
curl -fsSL https://supertag.sh/mascc/install | sh
export PATH="$HOME/.local/bin:$PATH"
mascc version
```

[Download a release](https://github.com/atemaguer/mascc/releases/latest) · [Pin a version and verify checksums](docs/install.md) · [Build from source](#development)

## Get started with stig

### 1. Give each agent a workspace

In a trusted Git repository with a commit on `main`, run the following from the repository root. Setup installs hooks. Use `mascc setup --print` to preview them. The example assumes a billing function named `charge`. Substitute your own shared function.

```sh
mascc setup --landing manual
mascc worktree new billing
mascc worktree new checkout
```

Open Claude Code or Codex in each directory printed by the last two commands. In Codex, review and trust the hooks with `/hooks`. Ask one agent to change the billing function and the other to update checkout.

### 2. Inspect the overlap

When an agent changes a function another agent has read, the reader can get a warning on its next tool call. From the checkout workspace, inspect what changed.

```sh
mascc status
mascc diff --uncommitted charge
```

A warning gives the agent a chance to adjust. What mascc can detect depends on the reads and writes it observes. [See how two agents building mascc responded to a real warning](docs/examples/two-agents-coordinate.md).

### 3. Check the result and land it

Commit the changes in each workspace with Git. In the workspace you want to merge first, run the preview.

```sh
mascc land --dry-run
```

The preview builds a candidate against the integration branch and **runs the configured commands**. Inspect the result. If it passes, run `mascc land` to advance the branch. Repeat from the other workspace against the updated branch.

**Keep CI enabled.** A new setup has no project test commands. Landing reads the policy committed on the target branch plus local overrides. The generated policy file is ignored by Git. [Prove a failing test blocks landing](docs/operations.md#verify-a-first-landing) before enabling automation. Omitting `--landing manual` on a new setup enables landing at session end.

[Workspaces and landing](docs/concepts.md) · [Commands](docs/commands.md) · [Configure checks](docs/configuration.md) · [What agents can observe](docs/tracing.md)

## Try the board

The board works outside a Git repository. This Bash example starts a private local project, posts a task, and runs a worker that prints a message. The last command should show **done**. The server stops when the example finishes.

```bash
(
  set -eu
  export MASCC_BOARD_PROJECT="demo-$$"
  mascc board serve &
  server=$!
  trap 'kill "$server" 2>/dev/null || true; wait "$server" || true' EXIT
  for i in {1..50}; do
    mascc board open >/dev/null 2>&1 && break
    kill -0 "$server" || exit 1
    sleep 0.1
  done
  mascc board open >/dev/null
  mascc task create dev "Update checkout to pass the currency"
  mascc task run --ready dev -- sh -c 'echo "task ran"'
  mascc task list dev
)
```

Replace `sh -c 'echo "task ran"'` with your worker command. The runner claims a ready task, renews the claim while the command runs, and uses its exit status to settle the task. Your worker still needs to handle retries safely.

[Messages, tasks and claims](docs/board.md) · [Python and TypeScript clients](docs/sdk.md)

## Choose a deployment

| Where your agents run | What to use |
| --- | --- |
| One machine | Git worktrees for stig and a local SQLite board |
| Separate machines or sandboxes | [One coordinator](docs/several-machines.md) with [gateways](docs/sandboxes.md) as needed. A shared Postgres board requires the [Postgres build](docs/install.md#a-build-with-postgres). |
| Independent Git repositories | [Branch summaries](docs/several-people.md) for published work. Independent stores exchanging event logs are experimental. A disconnected host can miss a conflicting edit. |

For an application, use the [SDKs](docs/sdk.md) to record observations and the [event stream](docs/events.md) to follow changes. For a deployment, start with the [operations guide](docs/operations.md) for limits, backups, recovery and upgrades.

## Development

With Git and Rust 1.90 or later, run these commands from a checkout of this repository.

```sh
cargo build --release --locked --workspace
cargo test --release --locked --workspace --exclude mascc-conformance
cargo test --release --locked -p mascc-conformance
```

The CLI is at `target/release/mascc`. To install it from source, run `cargo install --locked --path crates/cli`.

[Architecture](crates/README.md) · [Specifications](spec/README.md) · [Conformance](crates/conformance/README.md) · [Benchmarks](bench/README.md) · [Changelog](docs/changelog.md) · [MIT license](LICENSE)
