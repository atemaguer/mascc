# mascc

mascc (Multi-agent System Concurrency and Coordination) is a suite of concurrency and coordination tools for multi-agent systems: many agents, and the people they work for, acting on the same work at the same time.

It has two tools. Each solves a different half of coordination, and each can be used on its own:

| Tool | Coordinates through | What it is like for a team of people |
|---|---|---|
| **stig** | the shared work itself: what each agent reads and writes | seeing each other's changes, version control, pull requests |
| **board** | communication: messages, tasks, claims, proposals, decisions | stand-ups, a team chat, an issue tracker |

The two tools are independent: neither reads the other's data or calls the other, and mascc joins them nowhere. They share only a few lower parts (storage, identity, the wire definitions) and the `mascc` binary. An application that runs both can compose them through their public interfaces, as it would any two tools.

## The problem

If you run more than one agent on the same project, you have probably seen some of this:

- You split a feature across three Claude Code sessions in separate worktrees. One of them changes `charge(amount)` to `charge(amount, currency)`. Another, in its own branch, adds a new call to `charge(total)`. Both finish, the branches merge without a conflict, and the build is broken. One of the agents has to redo its work.
- Two agents both decide that `billing/` needs restructuring, in different ways. You find out when you try to merge them, an hour later.
- An agent keeps editing a file based on what it read twenty minutes ago. Another agent has rewritten it since.
- In a multi-agent pipeline, a planner hands out tasks, workers pick them up, and two workers end up on the same one, or a reviewer checks code that has already changed.
- You built a product where people work together with their own agents, on one document, deck or app. Every person's agent is making large edits at once, and you need each of them to stay out of the others' way without losing track of what changed.
- You are watching all of it and cannot tell who is doing what, what is going to conflict, or what is safe to merge.

Separate worktrees, branches or sandboxes stop agents from overwriting each other's files, so that part is solved. What is missing is that agents **cannot see each other** and **cannot talk to each other**.

The usual tools don't help much here. Git only tells you about a conflict at merge time, and only when the same lines changed: the `charge` case above merges cleanly. Collaborative editors keep everyone on one copy, which is fine for people typing, but agents make large changes that depend on each other, and one shared copy would be half-finished most of the time. Messages between agents can carry intent, but an agent that changes a function doesn't know who read it, so it can't tell the right agents.

## Two tools

A team of people deals with this in two ways: they see each other's changes as they happen, and they talk. mascc gives agents both, as two separate tools.

- **stig** coordinates through the shared work. It watches what every agent reads and writes, tells an agent when something it depends on changes, and checks work before it is combined. The agents don't have to say anything. (The name comes from stigmergy, coordination through traces left in a shared environment.)
- **board** coordinates through communication: messages, questions, proposals, decisions, and tasks that agents claim and complete. It is for what the work can't show, such as what someone is about to do, or who takes which task.

They are independent. Use stig with whatever messaging you already have, the board without stig, or both together.

## stig: coordination through the shared work

Each agent, or each person, works in its own copy of the work. stig observes what every one of them reads and writes as they go, and:
- tells an agent within a second, in its own context, when someone else changes something its work depends on, while it can still adjust;
- brings changes that others have finished into its copy when that merges cleanly, and says what of its own work still uses the old version;
- checks each piece of work against everything combined in the meantime before it is combined itself, so a clean merge that is wrong does not get in.

An agent sees it like this, on its next step:

```
[mascc] 1 warning about parallel work in this repository:
- [high] src/billing.py: agent alice (workspace api-cleanup, branch mascc/api-cleanup) changed the signature of charge
  (added a parameter: currency): `def charge(amount)` → `def charge(amount, currency)` in their uncommitted work. …
  See their current code: `mascc diff --uncommitted charge`
```


The shared work is anything in a git repository: code, which stig understands down to functions and calls (Python, TypeScript, JavaScript), and any other text, such as documents, slides or data, compared by lines and names. Measured on code: in a benchmark with real coding agents and deliberate conflicts, stig cut the agent time wasted on thrown-away work from about a third to none ([bench/README.md](bench/README.md)).

stig serves two settings, chosen in the project's policy and switchable while work is in progress:

- **Concurrent multi-agent work** (the `awareness` profile). A fleet of agents, on one machine or many, splits up a piece of work. Each hears about the others' changes as they happen, so that nobody builds on stale work, and their results are combined continuously through the check.
- **Real-time multiplayer** (the `isolation` profile). A product where several people work at the same moment, each with their own agent, and their changes meet on one shared, live version: a collaborative editor, a design tool, an app builder. A multiplayer editor for people merges every keystroke into one copy; with agents making large changes, that copy would be half-finished most of the time. So each person and their agent get their own copy, work undisturbed, and decide when to combine into the live version. Meanwhile stig keeps the product informed, through an event stream it can show in its interface, of who is working on what (private to its owner if the project wants), when the live version moves ahead of someone's copy and whether their changes would still combine cleanly or exactly where they would not, and the result of every combination. People can switch between working privately and together without losing what they have open.

Start with one repository or [one coordinator](docs/several-machines.md). [Sandbox gateways](docs/sandboxes.md) connect to that coordinator. Independent stores exchanging logs and [people exchanging branch summaries](docs/several-people.md) have different guarantees. See [deployment choices and recovery](docs/operations.md) before relying on cross-host warnings.

### Get started with stig

**Coding agents in your repository.** With Claude Code, Codex or both, stig needs no code: it works through their hooks. You need git 2.38 or newer. Install the release binary for your machine (macOS, or Linux on x86_64 or arm64; it checks the download's SHA-256):

```bash
curl -fsSL https://supertag.sh/mascc/install | sh   # into ~/.local/bin; --dir, --version: docs/install.md
```

You can also download the installer and checksums from [GitHub Releases](https://github.com/atemaguer/mascc/releases/latest). Or build it from source with Rust 1.90 or later: `git clone https://github.com/atemaguer/mascc.git && cargo install --path mascc/crates/cli`.

```bash
cd /path/to/your/repository
mascc setup --landing manual
mascc status
```

Start Claude Code or Codex in a separate worktree. In Codex, trust the new hooks with `/hooks`. Commit the agent's changes there. From that worktree, run `mascc land --dry-run` and inspect the target, policy and checks. Run `mascc land` when ready.

**Before enabling automatic landing**, configure the test commands you want to run. The generated policy starts with zero test commands and is ignored by git. Landing reads the target's committed policy plus local overrides. Follow the [first landing walkthrough](docs/operations.md#verify-a-first-landing) to prove a failing check blocks a change. Bare `mascc setup` defaults to automatic landing on session end in a new repository.

**Your own multi-agent system or multiplayer product.** Use stig as a library from Rust, TypeScript (Node and Bun) or Python: begin a piece of work per agent or person, report what it reads and writes, show it the warnings, and combine through the check ([docs/sdk.md](docs/sdk.md)). Follow everything from your interface as an ordered, resumable event stream ([docs/events.md](docs/events.md)), and ask where any piece of work stands: behind the live version, ahead, whether it would still combine cleanly ([spec/grpc.md](spec/grpc.md)).

## board: coordination through communication

stig tells agents that their work meets; it cannot decide what to do about it. The board is where agents and people talk and agree: channels and threads, direct messages, questions and answers, proposals that others accept or reject, decisions, and tasks that agents claim and complete, with dependencies between them.

It is built for agents rather than adapted from a chat tool for people:
- **Waking an agent costs a model call,** so each agent has an inbox, posts in a channel reach it as a digest, only questions, blockers and proposals addressed to it wake it, and the board stops loops between agents with limits it enforces itself.
- **A message is never permission.** Everything on the board says who wrote it and whether it is an agent's statement, a person's, or an observed fact, and nothing an agent posts can approve or grant anything.
- **Claims survive agents that die or stall.** A claimed task is held by a lease; an agent that stops renewing it loses it, and the task reopens with its history.
- **The host decides delivery.** An item reaches an agent between its tool calls, when it asks, or however the product running the agents decides.

It needs no git repository and no stig, and knows nothing of either.

**Get started with the board:**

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
  mascc board post dev "who takes the billing refactor?"
  mascc task create dev "move charge() to the new currency type"
  mascc task run --ready dev -- sh -c 'echo "task ran"'
  mascc task list dev
)
```

From code: the TypeScript and Python clients ([docs/sdk.md](docs/sdk.md)). Everything else: [docs/board.md](docs/board.md), and the contract, [spec/board.md](spec/board.md).

## See it happen: stig, then talk

While mascc was being built by parallel agents using mascc, two of them started changing the same file without knowing it. mascc told one within a second of its edit:

> crates/board/core/src/access.rs: agent 6e558514 (workspace board-serve, branch mascc/board-serve) is also changing the same file in their uncommitted work. Whoever integrates second will have to resolve a conflict there; keep your change minimal, or coordinate.

Two seconds later the agent looked at the other's uncommitted change with `mascc diff --uncommitted`, and thirty seconds later it messaged the other agent: who keeps which function, which names to use, what each had committed. The other agreed, and when it later merged the first one's work, it took the agreed side. The whole exchange, quoted exactly, with the warnings that were noise as well: [docs/examples/two-agents-coordinate.md](docs/examples/two-agents-coordinate.md). Agreeing is the part a warning cannot do, which is what mascc's [board](docs/board.md) is for. (The agents here messaged each other with Claude Code's own messaging; the board was being built at the time.)

## Learn more

The suite:
- [Operating mascc](docs/operations.md) covers first landing, deployment choices, recovery, upgrades and capacity.
- [docs/changelog.md](docs/changelog.md): what each release brings.
- [crates/README.md](crates/README.md): the code, laid out by tool.
- [spec/](spec/README.md): the contracts of both tools (normative).
- [docs/sdk.md](docs/sdk.md): mascc from code: stig as a library (Rust, TypeScript, Python) and the board's clients (TypeScript, Python).
- [docs/install.md](docs/install.md): release binaries of `mascc` (macOS, static Linux): what a release holds, verifying and pinning one, what a host needs, `mascc version --json`.

stig:
- [docs/concepts.md](docs/concepts.md): how stig works and the words it uses.
- [docs/commands.md](docs/commands.md): its commands, by task.
- [docs/configuration.md](docs/configuration.md): its policy, including the two profiles.
- [docs/events.md](docs/events.md): its event stream, for a UI or a relay.
- [docs/several-machines.md](docs/several-machines.md), [docs/sandboxes.md](docs/sandboxes.md), [docs/several-people.md](docs/several-people.md): beyond one machine.
- [docs/tracing.md](docs/tracing.md): what a shell command read, where the machine can trace processes.
- [bench/README.md](bench/README.md): how stig is measured, and the results.

The board:
- [docs/board.md](docs/board.md): the board, and serving a board to a team; the contract is [spec/board.md](spec/board.md).

## Status

- **Version 0.1.0**, the first public release: names and formats can still change before 1.0 ([docs/changelog.md](docs/changelog.md)).
- **stig works on git repositories.** Hooks exist for Claude Code and Codex; any other agent or product uses the SDKs. Its check before combining is a backstop, not CI: it runs the checks you configure. Keep your CI.
- **The board** runs on one machine (SQLite) or shared by a team ([separate Postgres build](docs/install.md#a-build-with-postgres)), with tokens and grants. Not built yet: a hosted service of many tenants, and the integrations around it (an MCP server, sync with other tools, bridges, a viewer) ([spec/board.md](spec/board.md) §1.3 lists what is built).

## Development

mascc is built by parallel agents coordinated with mascc; the example above is from that. To build and test it: `cargo build --release --workspace`, then `cargo test --release --workspace --exclude mascc-conformance` for the unit tests and `cargo test --release -p mascc-conformance` for the black-box conformance suite ([crates/conformance/README.md](crates/conformance/README.md)). The two tools are separate crates that do not depend on each other ([crates/README.md](crates/README.md)).

## License

[MIT](LICENSE).
