# mascc specification

mascc stands for **Multi-agent System Concurrency and Coordination**. Its two tools have independent contracts and stores.

- The [board](board.md) coordinates tasks, messages and decisions for a project. It has its own service and requires no repository.
- [stig](sdk.md) records file accesses and checks changes across Git workspaces. Applications can use the [service](grpc.md), the library or [hooks](hooks.md). Coding agents are one example of a client.

The [CLI](cli.md) exposes both tools. Applications that combine them own the relationship between board tasks and stig transactions.

This directory specifies mascc's public surface: what any build of mascc must do, independent of how it does it. It is normative. The reference is the `mascc` binary (crates/); where the two disagree, [gaps.md](gaps.md) says which one is right.

| File | What it specifies |
|---|---|
| [cli.md](cli.md) | Every command, subcommand and option; the working directory; exit codes; stdout and stderr; which schema each `--json` output has. |
| [hooks.md](hooks.md) | The generic hook protocol and the Claude Code and Codex adapters: events, the stdin fields mascc reads, its answer (shape, size, when), the time budget, "a hook never fails the agent", how the harness is detected. |
| [policy.md](policy.md) | The policy file: every key, type and default; `rules` and the `isolation` presets; committed and local policy and how they layer. Schema: [schemas/policy.json](schemas/policy.json). |
| [findings.md](findings.md) | Every finding id (rule), its fields, when it fires, when it blocks; the diagnostic text; the SARIF mapping. Schema: [schemas/finding.json](schemas/finding.json). |
| [store.md](store.md) | Where the stig store lives, its SQLite schema and migrations, locking, and which parts other tools may read. |
| [sdk.md](sdk.md) | The SDK (`open`, `Transaction`): methods, arguments, results, errors, events. |
| [daemon.md](daemon.md) | The background runner (`mascc serve` is in grpc.md). |
| [grpc.md](grpc.md) | `mascc serve` and its gRPC service mascc.v1 ([proto/mascc/v1](../proto/mascc/v1)): running it, the socket, revisions, the calls, connection options, handles, leases, watch, compare-and-swap, errors, JSON names, compatibility, generating clients, what the hook does with a server, the hook's cost. |
| [distributed.md](distributed.md) | Distributed coordination (which parts are built): every host's log of events, global work ids, the hybrid logical clock, the log format and applying it (`mascc sync export` / `apply`), the planned git backend, guarantees, content policy, liveness and footprint, what a host system needs. |
| [board.md](board.md) | The board (§1.3 says which parts are built): messages, threads, tasks, claims, inboxes, wakes, grants and its gRPC service mascc.board.v1 ([proto/mascc/board/v1](../proto/mascc/board/v1)); independent of stig. |
| [gaps.md](gaps.md) | The open gaps: what the conformance suite can't observe, and where the build disagrees with this spec, with itself or with its docs; for each, the contract. |
| [schemas/](schemas/) | JSON Schemas (draft 2020-12, a small subset) of the `--json` outputs, the policy file and a finding. |

## How it is checked

`crates/conformance/tests/spec.rs` runs against `MASCC_BIN` (see [crates/conformance/README.md](../crates/conformance/README.md)):

- every schema uses only the keywords of the suite's validator (a dependency-free subset: `type`, `properties`, `required`, `additionalProperties`, `patternProperties`, `items`, `prefixItems`, `minItems`, `maxItems`, `enum`, `const`, `anyOf`, `oneOf`, `allOf`, `$ref`, `minimum`, `maximum`, `minLength`, `pattern`, and annotations), and every `$ref` resolves;
- the `--json` output of the commands, from a real run with two agents, a landing and a rejected landing, validates against its schema;
- `mascc --help` lists exactly the commands of cli.md, and `mascc <command> --help` names exactly the options on its **Options** line (plus **Other names**, minus **Accepted but not in --help**);
- the policy that `mascc setup` and `mascc policy init` write validates against `policy.json`, and invalid policies are rejected by both the schema and the build;
- every finding id the suite knows (`FINDING_IDS` in tests/spec.rs, from mascc-stig-core's `finding` module) appears in findings.md and in `schemas/finding.json`.

## Words

- **Work**, **transaction**: the changes of one workspace between two landings (`txn #<id>`).
- **Integration branch**, **target**: the branch work lands on (usually `main`).
- **Landing**: publishing work onto the target (`mascc land`), after validation.
- **Finding**: a concurrency anomaly found by validation; each kind is a **rule** with a level (`error`, `warn`, `off`).
- **Harness**: the coding-agent program that runs the hooks (Claude Code, Codex).
- **State directory**: `$MASCC_HOME/repos/<name>-<key>/`, which holds the store (`state.db`) and the local policy.
- **A peer's content source**: where mascc reads another work's files (its uncommitted changes). Every such read goes
  through it: the code in live warnings, `mascc diff --uncommitted`, the SDK's `read`, the warnings about peeked code
  that changed again or was dropped, and `mascc check --live`. On one machine it is the peer's workspace on disk; a peer whose
  workspace is gone has no source, and its work counts as dropped. A peer whose workspace is on another machine
  sends its files as a work-in-progress ref (`refs/mascc/wip/<txn>`), and its source reads that ref. (In the
  code: mascc-stig-core's `content::peer_source`; see [crates/README.md](../crates/README.md).)
