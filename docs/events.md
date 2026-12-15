# Following what stig does: the event stream

mascc (Multi-agent System Concurrency and Coordination) is a suite of concurrency and coordination tools for multi-agent systems, two independent tools, each usable alone: **stig**, coordination through the shared work, and **the board**, coordination through communication. This page is about stig's event stream.

A UI, a relay or a dashboard needs to know what stig does as it happens, without polling: who began work where, what each agent read and changed, where two pieces of work meet, what landed and why something was rejected. stig gives one ordered stream of events per repository (the board has its own, [board.md](board.md)). The contract is in [spec/grpc.md](../spec/grpc.md#events); this page shows how to use it.

## Where to get it

- **From the command line:** `mascc events --follow --json` prints one JSON object per line, from now until stopped. `mascc events --since 120 --json` prints everything after revision 120, then exits. It reads the store, so it works without a server.
- **Over gRPC:** the `Events` call of `mascc serve` (`proto/mascc/v1/events.proto`), also over TCP for clients on other machines and through `mascc gateway` for sandboxes.
- **From TypeScript:**

  ```ts
  const m = await open(repo);
  for await (const e of m.events({ since: lastSeen, kinds: ['landed', 'rejected'] })) {
    console.log(e.revision, e.kind, e.work?.agent, e.summary);
    lastSeen = e.revision;
  }
  // or
  m.on('landed', (e) => timeline.add(e.summary));
  ```

- **From Python:**

  ```python
  with mascc.open(repo) as m:
      for e in m.events(since=last_seen, kinds=["landed", "rejected"]):
          print(e["revision"], e["kind"], e["work"]["agent"], e.get("summary"))
      m.on("landed", lambda e: timeline.add(e["summary"]))
  ```

  `mascc.aio` has the same: `async for e in m.events(...)`.

`kinds` names the only kinds you get; without it you get the **default kinds**, every kind in the table below but `state`, `target-moved` and `peeked`, which come only when you ask for them. To get the defaults and one of those, ask for it with `also` rather than listing the defaults: `m.events({ also: ['peeked'] })` (Python: `m.events(also=["peeked"])`; `mascc events --also peeked`). A default kind a later version of mascc adds then reaches you without a change to your code. The stream's first response (`started`, over gRPC) lists the kinds it carries in `kinds`; it is empty from a server older than `also`, which ignores it.

## What comes

| Event | When | What it says |
|---|---|---|
| `begun` | a piece of work starts (its first observed tool call) | who (session, agent), the owner, the workspace, the branch, the task |
| `read`, `wrote` | the work read or changed files | the files, with merged line ranges (and symbols with `attention: symbols`), how many tool calls |
| `warned` | mascc queued a warning for the work's agent | the finding, its sentence, and its envelope: who made the other change, why, its state, why it concerns this agent |
| `synced` | the target was brought into the workspace | the new head |
| `ready` | the work is ready to land (prepared, or a readiness check found it ready) | the target |
| `invalidated` | it is no longer ready (a write after a prepare; the target moved under it) | why |
| `landing` | a landing started (by a person, a harness, or mascc on its own: `auto`) | the target |
| `landed`, `rejected`, `deferred` | the landing's outcome | the files, the checks, the candidate commit, the blocking findings, and the sentence to show a person (`summary`) |
| `ended` | the work landed or was aborted | its status |
| `policy` | the repository's policy changed (a Private/Together switch, a new landing mode): `work` is null | the new `profile`, what `changed`, what of it applies at once (`atOnce`) and to new work only (`newWork`), the values `before` and `after`, a `summary` sentence |
| `state` | where the work stands against its target changed: it fell behind (another work landed, someone pushed to the target), it committed, wrote, synced, a landing started or ended. Also for a work that landed, and for a workspace's branch with no work yet, when the target moves (`work` is null for the latter; its state names the branch and workspace). **Only when you ask for it** (`kinds: ['state']`, `on('state')`) | `state`: behind (how many, by whom, their landing sentences), ahead, whether syncing would fit, the landing, who lands it, as of which revision: what `state()` returns ([commands.md](commands.md#where-a-work-stands-mascc-state)) |
| `target-moved` | the target branch moved, also when no work is open: a landing, or a push made outside mascc (seen by `mascc serve`, or at the next landing); `work` is null. **Only when you ask for it** (`kinds: ['target-moved']`, `on('target-moved')`) | `target`, `from` and `to` (the tips), `commits`, `who`, and for a landing its `sentence` ("The changes landed in main.") and `landing` |
| `peeked` | the work saw another work's unlanded code: a look with `mascc diff --uncommitted` (`via: peek`: looking is not depending, no dependency and no effect on landing order), a read of it (`via: read`: the SDK's `read`, or a Read of the file in the other work's workspace) or a warning that showed the other work's version of a function (`via: warning`). A read or a warning is a dirty read: this work may now rest on code that has not landed. **Only when you ask for it** (`kinds: ['peeked']`, `on('peeked')`) | `peer` (the other work's transaction), `peerTask` (its task), `path`, `symbol`, `via` (`peek`, `read` or `warning`) |

Every event has `revision` (the store's), `kind`, `ts` and `work` (`txn`, `session`, `agent`, `owner`, `workspace`, `workspaceName`, `branch`, `task`).

A `state` event comes for every open work after each landing, so "you are now behind" arrives without polling:

```ts
m.on('state', (e) => {
  const s = e.state;
  if (s.behind && s.behind.count > 0) show(e.work.agent, `behind by ${s.behind.count}: ${s.behind.commits[0]?.landing?.sentence ?? ''}`);
  if (s.fits && !s.fits.clean) show(e.work.agent, `syncing would not fit: ${s.fits.units.map((u) => u.path).join(', ')}`);
});
```

With `mascc serve` running, commits, observed writes and target moves made outside mascc also give one within half a second (a burst of changes is one event); without it, states are recorded at landings. When the target moves, a `target-moved` event comes first, then a `state` for every branch the store knows on it (open works, works that landed, workspaces with no work yet):

```ts
m.on('target-moved', (e) => show(`${e.target} moved: ${e.sentence ?? `${e.commits ?? 'some'} commit(s) by ${e.who}`}`));
```
 The current state, before any event: `m.state({ work })`, or `m.state()` for every open work.

Reads and writes are **coalesced**: a burst of tool calls of one agent is one `read` event listing every file, until something else happens to that work or 250 ms pass (`coalesceMs`). `attention: 'off'` leaves them out, `files` (the default) gives paths and lines, `symbols` adds the functions and classes.

## Resuming, and slow readers

The stream is ordered by revision. Keep the revision of the last event you handled; subscribe again with `since` set to it after a restart, and you get every later event once. There is nothing to compact: any revision can be replayed from the store.

mascc never waits for a subscriber. Each one is read for on its own into a bounded buffer (`buffer`, default 1000 events); if a subscriber falls that far behind, mascc stops reading for it and sends a `gap` with `resumeFrom`, and the stream ends. Every event up to `resumeFrom` was sent. The SDKs subscribe again from there by themselves (they yield the gap so that you know), unless you pass `resume: false`. A dropped connection is resumed the same way. Hooks and landings do not wait for a subscriber to drain its queue. They still share CPU, storage and memory with subscribers. A coordinator accepts up to 256 concurrent Watch and Events subscriptions combined. On `RESOURCE_EXHAUSTED`, close unused streams and retry with backoff. See [operations](operations.md). Before its gap, a subscriber that stopped reading may get a few more events than its buffer holds: the ones that fit in its connection's HTTP/2 window, which were on their way before the server could tell that it had stopped. A stalled subscriber costs the server its buffer and that window, however long it stays stalled.

## Privacy: who sees whose attention

Several people's agents in one repository (the `isolation` profile) may not want everyone to watch what their agent reads and changes before it lands. The policy key `signals.events` says who sees it:

- `all` (the default of the `awareness` profile): every subscriber sees everything.
- `owners` (the default of the `isolation` profile): the `read`, `wrote`, `warned`, `synced` and `invalidated` events of open work go only to its owner, and to the users listed in `signals.observers` (a coordinator's dashboard, a reviewer). Everyone else sees that the work began, became ready, started landing, landed or was rejected, and ended, and its `state` without what it changes (`ahead` and `fits` are null, `private` names them; `state()` answers the same way).

```json
{ "profile": "isolation", "signals": { "observers": ["alice"] } }
```

Once work has landed it is on the target, and its reads and writes are no longer private: a replay after the landing shows them to everyone. A warning about another user's open work also follows `warn.other_users` (`names`: without their code; `none`: left out).

Who a subscriber is: over TCP, the user of its token; through a gateway, the sandbox's user. On the Unix socket a local harness says whom it subscribes for (`as: 'alice'` in TypeScript, `as_user="alice"` in Python, `asUser` on the wire), as it names the owner of its sessions; without it, the server's own user. Both keys are read from the repository's policy files, never from a client, so a subscriber can't widen what it sees. `mascc events --as <user>` shows what that user would see; it protects nothing, since whoever runs the CLI can read the store.

**Switching while it runs.** Write the new setting to the policy (the local one, for a switch a UI makes) and mascc applies it from the next call: `mascc serve` notices within a tick and sends a `policy` event, or call `m.reloadPolicy()` for the answer at once. Each event is judged by the setting in force at its revision: after a switch to `all`, others see what open work reads and writes from then on, not what it did before; after a switch back to `owners`, no more of it. A replay shows what was shown live. Follow the `policy` events to know when to change your view (Private ↔ Together) without restarting your subscription.
