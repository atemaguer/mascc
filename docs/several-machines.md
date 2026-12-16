# Several machines, one coordinator

Use one stig coordinator when agents on different machines need to see changes to shared files as they work. To distribute tasks independently of those files, see [running a shared board](board.md#running-a-shared-board-on-postgres).

stig's facts about a repository (who read and wrote what,
the warnings, the landings) live in one store, on one machine: the **coordinator**. This page shows how agents on
other machines use it. Each such machine works in its own **clone** of a shared git remote, joined to the coordinator.
The agents' hooks and SDK programs work as on one machine: they are warned about each other's changes, and their
landings are checked against everybody's work.

What crosses the network:

- **mascc's metadata**, over gRPC on TCP, with TLS and a bearer token per user: the agents' observations, the warnings
  waiting for them, the landing requests.
- **Code**, through git only: each clone pushes its uncommitted state to a work-in-progress ref on the shared remote
  (`refs/mascc/wip/<workspace id>`); the coordinator fetches it from there. The coordinator never reads a clone's
  directory.

The reference is [spec/grpc.md](../spec/grpc.md) ("Transport", "Identity", "Workspaces on other machines", "The
forwarding process", "Landing from another machine").

## 1. On the coordinator

In the repository (its main checkout), with mascc set up (`mascc setup`):

```bash
# A self-signed certificate and key, in the state directory. Prints the certificate's path: give that file to the
# other machines (they trust it as their CA). Use --tls-names to add the names the other machines use for this host.
mascc serve --tls-init --tls-names coordinator.example.org

# One token per user. Each command prints a new token: give it to that user only.
mascc serve --token-add alice
mascc serve --token-add bob

# The shared remote the clones push to and fetch from. Prints its path (or URL).
mascc workspace remote

# Serve: the Unix socket for this machine, and TCP for the others.
mascc serve --listen 0.0.0.0:7443
```

- The tokens are in `tokens.json` in the state directory (`mascc store path --dir`): `{"<token>": "<user>"}`. Remove a
  line to revoke a token; the running server reads the file again within a moment.
- By default the shared remote is a bare repository in the state directory. To use another one, give it once:
  `mascc workspace remote --remote <path or URL>`. The other machines must be able to clone it and push to it (for
  example over SSH).
- With your own certificate: `--tls-cert <file> --tls-key <file>`.

## 2. On each other machine

Install mascc there too. Then join a clone to the coordinator:

```bash
export MASCC_SERVER=coordinator.example.org:7443
export MASCC_TOKEN=<the token for this user>
export MASCC_CA=/path/to/the/coordinator/cert.pem

mascc workspace join ~/work/shop --remote ssh://git.example.org/shop.git --branch alice-units
```

This clones the shared remote, registers the clone with the coordinator (the token's user owns it), puts it on its
branch, keeps the token and the CA in the clone's git directory (the token file is private), installs the Claude Code
hooks (`--agent codex`, `all`, or `none` for SDK programs) and publishes the clone's first state.

Then start the agent in the clone as usual. Nothing else changes for it:

- **Its hook never waits for the network.** It records each event on this machine and answers at once from a local
  cache of news. A background process (one per clone) sends the events to the coordinator in order and keeps the cache
  up to date (it follows the coordinator's watch). The coordinator applies each event once, even when it is sent twice.
- **Warnings arrive one step later** than on the coordinator's machine: the event that causes a warning is sent in the
  background, so the agent sees the warning at its next tool call.
- **If the coordinator stops answering**, the events wait on this machine and are sent when it answers again. After
  3 seconds without an answer the agent is told once: its work is recorded, it is not told about other agents' changes
  meanwhile, and it should check with them before it changes code they may be using.
- **Bringing the target in** is the agent's job in a clone of another machine (`git fetch origin` and
  `git merge origin/main`): the coordinator does not merge in a directory it cannot reach. After each landing the
  background process fetches the target, so `git merge main` also works.
- **Landing**: `mascc land` in the clone sends everything first, then asks the coordinator to land. The landing check
  runs on the coordinator, with everybody's facts; the coordinator pushes to the shared remote.

`mascc workspace publish` in the clone does now what the background process does (publish, send, refresh the news) and
says whether the coordinator answered. The commands that read the store (`mascc status`, `check`, `log`, `diff`) run on
the coordinator's machine; in a joined clone, `mascc land`, `mascc workspace publish` and the hook work.

## 3. SDK programs

The same program works with a coordinator on its own machine and with one on another machine. The coordinator is
chosen by options or by the environment, never by the program's logic:

| | Rust (`mascc-stig-sdk`) | Python (`mascc`) | TypeScript (`mascc`) |
|---|---|---|---|
| address | `OpenOptions::server` | `open(..., server=)` | `open(dir, { server })` |
| token | `OpenOptions::token` | `token=` | `token` |
| CA file | `OpenOptions::ca` | `ca=` | `ca` |
| default | `MASCC_SERVER`, `MASCC_TOKEN`, `MASCC_CA`, else what a joined clone names | the same | the same |

With a coordinator on another machine, `begin(<path of a joined clone>)` names the clone's workspace, and before an
observation, a validation, a prepare or a commit the clone publishes its state, so the coordinator reads what is on
this machine's disk. A client never starts a coordinator on another machine. Join the clone with `--agent none` when a
program, not an agent with hooks, works in it. The Python and TypeScript SDKs publish with the coordinator's
`Publish` call: they send the commits it lacks (a git bundle) and the changed files. So a machine where only SDK
programs work needs git, not the mascc binary, once the clone is joined (`mascc workspace join` itself is the mascc
binary). Agents with hooks need the mascc binary: the hook is `mascc hook`.

See crates/stig/sdk `tests/remote_program.rs` and examples/sdk_agent.rs: one program, run against a coordinator on
the same machine and against one on another machine.

## 4. Who may do what

- A user is who the token says, never what the client says.
- Each workspace belongs to the user who joined it. Over TCP, a user may work only in their own workspaces: observing,
  taking warnings, syncing, preparing, landing and aborting in another user's workspace are refused (`forbidden`).
- Every user sees the others' news: their agents are warned about each other's changes, as on one machine.
- What one user's agents see of another user's open work is a policy setting on the coordinator,
  `warn.other_users` (spec/policy.md): `all` (the default: their code too), `names` (which file and which function
  changed, never a line of code), or `none` (nothing; only the landing check sees it). It applies to warnings, to
  `mascc diff --uncommitted` and the SDKs' `read`, and to `check --live`. Set it in the coordinator's policy, for
  example in the local policy file next to its store:

  ```json
  { "version": 1, "warn": { "other_users": "names" } }
  ```
- Clients on the coordinator's own machine (its Unix socket) act as the coordinator's own user.

## 5. Locks, the automatic sync and landing at the end of a session

They work in a clone of another machine as on the coordinator's machine, with a delay of about a second:

- **Write locks** (`deny` and `ask` path rules). The clone's hook can't ask the coordinator at each write (it never
  waits for the network), so the clone's background process keeps a copy of the locks, asked again every second. If
  the coordinator does not answer for 3 s, the lock can't be checked: by default the write goes ahead and the agent is
  told (`lease.unreachable: allow`). Set `"lease": { "unreachable": "deny" }` (or `"ask"`) to refuse instead.
- **The automatic sync** (`automation.sync: auto`). The coordinator decides that a landing concerns the work; the
  clone's hook merges the target in place at the agent's next step, and the agent is told one step later. While
  another tool call of the clone is running, the hook waits for the next step, and the agent is told so at once, as on
  one machine. Every sync the coordinator judged due is recorded there: merged, or skipped with its reason.
- **The landing at the end of a session** (`automation.landing: on-done`). When the session ends, the clone's state is
  published and the coordinator lands the committed work, with the landing check there.

## 6. Without a coordinator: each host's own store

Distributed coordination ([spec/distributed.md](../spec/distributed.md)) is the next model: no coordinator, every
host keeps its own store and its own log of the events it records, and every store is the merge of all logs. The logs
travel through the git remote the hosts already share, under `refs/mascc/` (a normal clone doesn't fetch them).

```bash
# On each host, MASCC_MACHINE names it, once per repository: a letter or digit, then letters, digits, '.', '_', '-'.
export MASCC_MACHINE=laptop
mascc sync --once        # fetch the other hosts' logs and apply them, then push this host's (one exchange)
mascc sync               # or keep exchanging: every 2 s, every 10 s while nothing is new (sync.interval, sync.idle_interval)
```

To push at the end of every turn, prepare and landing as well, set the transport in the policy:
`{"version": 1, "sync": {"transport": "git"}}` (the remote is `origin`, else `sync.remote`). After an exchange, this
host's store has the other host's works (named `laptop:<id>`), their reads and writes and the warnings they make, as
one machine would; an agent is told at its next tool call. The work in progress of attached works travels too, so
warnings quote the other host's code. Without the network, `mascc sync export --out laptop.jsonl` and `mascc sync
apply laptop.jsonl` carry a log as a file. Locks and landings across hosts are not distributed yet.

A task is one work across hosts. When an attempt moves (an orchestrator restarts it on another host), attach the task
there as usual: once that host has synced the first host's log, `mascc workspace attach --task <key>` continues the
same work, with the same workspace id (pass it as `MASCC_WORKSPACE`), and the warnings queued for it follow it under
their ids. The first host learns it at its next sync and stops recording the work (its agent there is told once). One
task's works on two hosts never warn each other. To hand a work over on purpose, run `mascc workspace release --task <key>` on the host that has it: its
sessions there end, and the next attach of the task, on any host, continues it. Only the host that has the work
ends it: `mascc land --record` or `mascc abort --task` on another host is refused and names the host that has it.

If two hosts attach one task before either has synced the other's log, each starts a work of it. Their next syncs
make them one: the work that began first is the task's work, on every host, and the other joins it. The joined work's
host stops recording it, keeps what it did (its events, and its work in progress on the remote), and tells its agent
once to stop; attach the task again on that host to continue the task's work there. A task attached again after its
work landed or was abandoned is a new work, and is not joined.

Hosts may run different mascc releases. `mascc version` names the two versions that matter: the store's schema
(`store schema`, the host's own: a store a newer mascc wrote is refused by an older one, which says to use that
version) and the log format (`log format`, `mascc-log/<n>`: what the hosts exchange). A release that changes the
log format only in ways an older reader understands keeps the number. When a host's log reaches a batch of a newer
format than this host's mascc reads, this host applies none of it and nothing after it, keeps syncing with every
other host, and says so in `mascc sync --once` (exit 1) and `mascc status`: `host <id> writes log format <n>; this
mascc reads up to <m>: upgrade`. Upgrade mascc on this host and the next sync applies that host's log from where it
stopped. Upgrade the readers first: a host of the newer release reads the older format
([spec/distributed.md](../spec/distributed.md#versions-built)).

## 7. What does not work yet across machines

- Boundary commits and readiness probes (`automation.boundaries`, `automation.landing: auto`) are not done for clones
  of other machines.
- A machine with no network of its own (a sandbox) reaches the coordinator and the shared remote through a gateway:
  see [sandboxes.md](sandboxes.md). The `sandbox` kind of workspace is the next step.
