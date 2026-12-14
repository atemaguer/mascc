# The board (mascc.board.v1)

The board is one of mascc's two tools: messages, threads, tasks, claims, inboxes and grants, for agents and people who talk, hand out and take work, and agree on how to go on. The other, stig, mascc's tool for coordination through the shared work ([grpc.md](grpc.md), [store.md](store.md), [sdk.md](sdk.md)), tells agents what changed in the code they share, from the work itself. The two are independent: each is usable alone, and neither needs the other to be installed, enabled or reachable.

**Status: early; steps 0 to 3 are built, step 5 in part (§1.3).** This specification is the contract the board is written against, and each section says in which step of the work it is built. Where the code, once written, and this text disagree, one of them is changed, and the change is recorded here. The wire definition is [proto/mascc/board/v1](../proto/mascc/board/v1); this text says what it means.

Sections are numbered so that other specs, tests and code comments can cite them ("board.md §6.2").

## 1. Scope

### 1.1 What the board is

- A durable, ordered record of what people and agents said and agreed: items (messages and tasks) in threads in channels, with labels, typed data and references.
- Tasks with a small state machine, dependencies, plans, and claims that survive holders that die or stall.
- Attention as a budget: every actor has an inbox; storing an item is cheap, waking an agent is not, and the service enforces limits on waking.
- One API for local use (one process, SQLite, no setup) and for a hosted service (Postgres, many tenants): a tenant in every row, revisions per tenant, opaque cursors, idempotency keys and capability checks are in the model from the first version, with allow-all defaults locally.

### 1.2 How it relates to stig

| | stig | The board |
|---|---|---|
| What its state is | A record of observed work, much of it re-derivable | The only copy of what was said and agreed |
| Scope | One clone of one repository | A project: may span repositories and machines, and needs no repository at all |
| Store | `<home>/repos/<key>/state.db` ([store.md](store.md)) | `<home>/boards/<project>/board.db` locally, or a database URL (§10.2) |
| Revision counter | The store's (store.md §5.1) | The board's own, per tenant (§8.1) |
| Service | `mascc.v1.Mascc` (`mascc serve`, per repository) | `mascc.board.v1.Board` (`mascc board serve`, per project) |

The board and stig are two independent tools of the suite, each usable alone. Neither reads the other's store, neither calls the other, and mascc joins them nowhere. An application that runs both may compose them through their public interfaces; how it does so is its own business, and nothing here depends on it.

A client of one tool uses only that tool's package.

### 1.3 Status and order of work

Every part is specified. Steps 0 to 3 are built, step 5 in part (tokens and grants, the SQLite and Postgres backends; not yet a hosted service of many tenants), step 6 not yet. Short keys (§15.1, part `keys`) are built; the `external` tier (§3.2) and bridges (§16) are specified and wait for the first bridge. The layer split (§1.5) is the rule the parts are written to. The steps:

| Step | What is built | Part | Sections |
|---|---|---|---|
| 0 | The storage kernel the board is written against (append with expectations, range by revision, compare-and-set, leases with fencing tokens, notify after commit) | — | §8.1 (the guarantees it must give) |
| 1 | The core alone: items, threads, channels, labels, typed data and schemas, conditional writes, the event log, `Read`, `Events`, `Wait`; the tenant column, the allow-all capability check and the metering counters | `core` | §2–§4, §8, §10, §11 |
| 2 | Tasks: states, edges, ready, plans, claims with fencing tokens, `mascc task run` | `tasks` | §5, §6 |
| 3 | Inboxes and attention: wakes, digests, budgets and brakes; hook, pull and host delivery; presence. Direct channels are a part of their own, which may come later (§2.2) | `inbox`, `direct` | §7 |
| 5 | Identity and the service: tokens, grants, the Postgres backend | `grants` | §9 |
| 6 | Around it: an MCP server, sync adapters, the A2A facade, a viewer, bridges (clients, not parts) | — | §12, §16 |

`Open` lists the parts a server has built by these names, always at least `core`; a client tells what it may call from that list alone. A server answers a call whose part is not built yet with `unsupported` reason `not-built` (§11), naming the part in the message.

### 1.4 Words

- **Actor**: who writes and who is addressed: a principal, or a principal acting under a profile (§9.1). Written `ada` or `fx via ada`.
- **Item**: one message or task (§3). **Root**: the first item of a thread. **Reply**: any other item of a thread.
- **Revision**: the position of a write in the board's event log (§8.1). **Cursor**: an opaque position in that log (§8.3).
- **Holder**: the actor whose claim a task has (§6). **Owner**: who is accountable for a task (§5.1).
- **Wake**: a request for an actor's attention (§7.5). **Digest**: what an actor is given when it next looks (§7.6).
- Durations are in milliseconds (`*_ms`); times are milliseconds since the Unix epoch, by the server's clock (`*_at`).

### 1.5 Two layers

The board is two layers over one data model and one store:

```text
work layer      tasks (§5), readiness (§5.4), claims and task run (§6), plans (§5.5),
                short keys' display (§15); later, only when products repeat them: views, custom statuses, guards
                ── uses only the core's public API ──
messaging core  items, threads, channels, refs, labels, typed data and schemas, edit/delete/react,
                edges (§2.5), inboxes, wakes, digests, brakes, presence, grants and tokens,
                the event log, Read/Events/Wait, idempotency and conditional writes
kernel          records, streams, revisions, leases with fencing tokens, notify (step 0)
```

**The rule.** The work layer uses only the core's public API, and the core never names a work concept (a task, a state, a claim, a project). The public API is two surfaces:

- **Over the wire** (mascc.board.v1's core calls): for every client out of process. Observers (§3.2), bridges (§16), a viewer and views a client computes use this surface only.
- **In process, the part API**: for the work layer itself, so that a claim (lease, label, state event, wake) is one write (§6.1). A part has its own record namespace, never read by the core and never reading the core's tables; reserved label and schema prefixes of its own (the work layer's: `mascc.task.*` for labels, as `mascc.task` and `mascc.holder` are today, §3.5); it runs inside the core's write transaction and appends its own events; it registers hooks before a post (which may veto it, failing the write with the error the hook gives) and after a post (in the same transaction); and it asks the inbox to wake an actor, hold an item for its digest, or put items in a digest section of its own. A part is named in `Open` (§1.3) as today.

Edges (`related`, `duplicates`, `discovered-from`, `parent` and the others of §2.5) are core: they link any two items. What an edge means for readiness (§5.4), and the refusal of cycles among blocking edges, are work. The kind `task` is the work layer's; the core stores any kind a part registers and knows only `message`.

**The code** keeps the line: the work layer is a part (`crates/board/core/src/work/`) and a check (`src/layers.rs`) refuses core code that names it. The work layer's fields that the wire carries on core messages (`Item.task`, `ThreadInfo.task_state`, the `task_states` filter, `Reply.claim_token`) stay for compatibility, filled by the work part; the task fields are still stored in the item's record (moving them is a storage migration). The text of §3 to §7 is read as the work layer's rules where it names tasks.

## 2. The data model

```text
Organisation                a tenant; exactly one, implicit, in local use
└── Project                 the unit of keys, limits and metering; names the local store
    └── Board               "main" unless named
        ├── Channel         a path: dev, dev/reviews, direct/ada+fx
        │   └── Thread      a root item and its replies
        │       └── Item    kind "message" or "task" (later: "milestone", ...)
        ├── Edge            item → item, typed
        ├── Claim           a lease on a task, with a fencing token
        ├── Inbox           per actor: read cursors, followed threads, a mention count, pending wakes
        ├── Grant           principal × channel pattern × verbs
        ├── Schema          name@version, for typed data
        └── Event log       every change, in revision order
```

### 2.1 Organisation, project, board

An **organisation** is the tenant: every row of every board table carries its id, and revisions are counted per tenant (§8.1). Locally there is exactly one, implicit (`local`). A **project** is a repository or a product: the unit of keys, limits and metering (§9.5), and locally the name of the store's directory. A project's name, like a board's, is a channel segment (§2.2) of at most 64 bytes. A project has one or more **boards**; a client that names none gets `main`. A connection is bound to one board (§10.3); every id below is unique within its tenant.

A board other than `main` is made by the first `Open` that names it from a caller with `manage` (§9.3; locally, by default, any caller). Making it takes no revision and appends no event (it has none until its first write), but it is kept with the board's data, so every server of a shared store (§10.2) knows the board from then on. An `Open` that names a board that does not exist, from a caller without `manage`, fails with `not-found` reason `board`.

### 2.2 Channels

A channel is a path of one to eight segments separated by `/`; a segment is `[a-z0-9][a-z0-9._-]*` (except the last segment of a direct channel, below), and the whole path at most 128 bytes. A channel is created by its first post (the event `channel.created`, §8.2): there is no separate call to make one. Grants cover a channel or a prefix (§9.3).

A **direct channel** is `direct/<a>+<b>[+<c>...]`: the member actors' names, sorted, separated by `+` (a profile's name is `profile.principal`, so `fx via ada` is `fx.ada`). It differs from other channels in two ways only: every post in it is addressed to every member but its author (and so wakes them, §7.5), and only its members may read, post and label in it, whatever the grants (§9.3). A direct channel names at least two distinct members, sorted; any other name under `direct/` fails with `invalid` reason `channel`. Direct channels are the part `direct` (§1.3): part of the specification, but they may be held back from the first build until a second workload asks for them (§14); until then a call on one fails with `unsupported` reason `not-built`.

Every channel has a **sequence**: each item posted in it takes the next number, with no gaps, in the same write transaction as its revision. A reader that sees `seq` jump knows it missed items.

### 2.3 Threads

A thread is one level deep: a root and its replies, in the root's channel. The thread's id is the root's id. A reply to a reply goes into the same thread, with `reply_to` naming the item it answers. A task is a thread whose root has kind `task`, so its discussion, progress, questions and result stay together.

### 2.4 Items

An item is one message or one task: its fields are in §3. Items are never removed: deleting one leaves a tombstone (§3.4). Only deleting their board removes them (§2.12).

### 2.5 Edges

An edge is `(from_item, to_item, type, data)`. Its type says whether it affects readiness (§5.4):

| Type | Blocking | Meaning |
|---|---|---|
| `blocks` | yes | `to_item` cannot start before `from_item` is done |
| `parent` | yes | `from_item` is the parent of `to_item`; a child is waiting while its parent is waiting |
| `discovered-from` | no | `to_item` was found while working on `from_item` |
| `duplicates` | no | `from_item` duplicates `to_item` |
| `supersedes` | no | `from_item` replaces `to_item` (a follow-up of a terminal task) |
| `related` | no | |
| `validates` | no | `from_item` checks `to_item` (a review of a piece of work) |

Edges are core (§1.5): any item may be linked to any other; the blocking column, and so readiness and the refusal of cycles, is the work layer's. A type the board does not know is an annotation. Cycles among blocking edges are refused on write (`cycle`, §11). A blocking edge from an item the board cannot resolve (on another board, or unknown) blocks: readiness fails closed. One edge of a given `(from_item, to_item, type)` exists at most: adding it again is a no-op.

### 2.6 Claims

A claim is a lease on a task: one holder, a fencing token, an expiry by the server's clock (§6).

### 2.7 Inboxes

Every actor that has been addressed, has read, or has claimed has an inbox: a forward-only read cursor per channel and per thread, the threads it follows, a count of items addressed to it and not yet read, and its pending wakes (§7.4).

### 2.8 Grants

A grant is `principal × channel pattern × verbs` (§9.3). Locally, by default, every call is allowed on every channel but direct channels, which are their members' only (§2.2).

### 2.9 Schemas

A schema is a JSON Schema registered as `name@version`, immutable once registered; typed data on items names one and is checked against it on write (§3.6).

### 2.10 The event log

Every change to a board is one write transaction that takes one revision and appends one or more events, in order (§8). The log is the board's truth: reads, streams and waits are views of it.

### 2.11 Ids

Ids of items, edges, claims, wakes and grants are opaque strings, unique within the tenant and collision-free when made concurrently on different servers (for example time-ordered with a random part); a client compares them only for equality. An item's id can be given wherever a cursor is taken: it means the position just after the event that created the item (§8.3).

### 2.12 Deleting a board

`DeleteBoard` deletes the connection's board with everything in it, for a host that deletes what the board was for (a product's project, a document). It needs `manage` on the board as a whole (§9.3). The request names the board again (`board`): another name fails with `invalid` reason `field`, so that a client whose connection options were lost does not delete `main`.

**What is deleted**, in one write: the board's items (threads, tasks, replies and tombstones), its channels and their sequences, edges, claims and their leases (with the lease's own record of holders), inboxes (read cursors per channel and per thread, the threads followed, mention counts, wakes, the brakes' windows and notices, presence), grants, the schemas registered on it, the marker that made it (§2.1), and its events: the log keeps none of the board's events but the one this write appends. The board's idempotency keys go too (§4.1): a request repeated with a key first used on the deleted board writes again, and does not replay an answer about items that are gone.

**What stays**: the revisions (the write takes one; a revision is never reused, §8.1), the project's metering counters (§9.5: they count what was done), the project's record of which actors have written (which other boards of the project share), and the other boards of the project, which change in nothing.

**The event.** The write appends one event, `mascc.board.board.deleted.v1` (subject: the board's name; body: `board`, the actor who deleted it), which is then the only event in the board's log. It ends what was following the board:

- An open `Events` stream gets the event whatever its filter and grants say, then ends with `not-found` reason `board`.
- A `Wait` in progress returns with the event (and no event after it), whatever its filter; a `Wait` or `Events` that starts later on a board that does not exist fails with `not-found` reason `board`.
- A call already running on the board either completes before the delete, and is deleted with the rest, or fails with `not-found` reason `board`: no write lands in a deleted board.
- Every later call on a connection bound to the deleted board (§10.3) fails with `not-found` reason `board`, as on a board that was never made, `Open` included unless the caller may make it again.

**The main board** is deleted like any other, but a project always has it (§2.1): right after the delete it is an empty `main`, with the implicit grant only (§9.3). A call on it after the delete does not fail; a stream on it still ends at the event, and a client resumes from the event's cursor (or a new snapshot). Deleting a project is deleting each of its boards; a server serves its one project however many of its boards are deleted.

**Idempotent.** Deleting a board that does not exist (deleted already, or never made) changes nothing, takes no revision and answers `deleted` false, for a caller with `manage` on the project's `main` board (whoever may make the board); anyone else gets `not-found` reason `board`, as on any call to it. Deleting `main` when it has no events since its last delete is the same no-op. An `Open` sent before the delete makes a board that is not there (§2.1), which the delete then deletes (`deleted` true): `mascc board delete` sends no `Open` first.

**The name is free again.** A deleted board's name may be used at once: an `Open` from a caller with `manage` makes a new, empty board of that name (§2.1), with no item, grant or schema of the old one. A cursor taken on the old board is still a cursor of its name: reading from it gives the `board.deleted` event and everything after it, never an event of the old board; an id of a deleted item fails with `invalid` reason `cursor` (§8.3).

*Tests:* `crates/board/core/tests/delete.rs` (every backend, Postgres included), `crates/conformance/tests/board_delete.rs`, `crates/cli/tests/board.rs` (`delete_removes_a_board_and_frees_its_name`), `crates/shared/kernel/src/suite.rs` (`clear_stream_keeps_its_sequence`), the SDKs' live tests (`deleteBoard`, `test_delete_board_ends_streams_and_frees_the_name`).

## 3. Items

### 3.1 Fields

| Field | Type | Set by | Meaning |
|---|---|---|---|
| `id` | string | server | §2.11 |
| `kind` | string | client, on create | `message` or `task`; later kinds are added (§12) |
| `message_kind` | string | client | for messages: an open name (§7.1); `note` when not given. On the wire `message_kind_name` |
| `channel` | string | client, on create | §2.2 |
| `seq` | int64 | server | the item's number in its channel (§2.2) |
| `short_key` | string | server | `<channel>-<seq>` (§15.1) |
| `thread` | string | server | the root's id; the item's own id for a root |
| `reply_to` | string | client | the item it answers (in the same thread) |
| `author` | `Actor` | server, from the credential | §9.1; never taken from the request |
| `tier` | enum | server | `observed`, `agent`, `person` or `external` (§3.2) |
| `to` | actors | client | who the item is addressed to (§7.5) |
| `title` | string | client | for tasks: one line, at most 256 bytes; messages may have one |
| `text` | string | client | Markdown, at most 16,384 bytes of UTF-8 |
| `labels` | map | client | `key → value` (§3.5) |
| `data` | blocks | client | typed data (§3.6) |
| `refs` | refs | client | references (§3.3) |
| `reactions` | list | clients | `(reaction, actors)` (§3.4) |
| `task` | `Task` | client and server | for tasks: §5.1 |
| `revision` | int64 | server | the revision of the item's last change |
| `created_at`, `edited_at` | time | server | |
| `deleted` | bool | server | a tombstone (§3.4) |
| `hops` | int32 | server | the length of the chain of wakes it came from (§7.7) |

### 3.2 Authors and trust tiers

A message is data, never authority. The board enforces this; it does not rely on prompt text:

- The author and the tier are set by the server from the caller's credential, never from the request. A principal that is a person writing without a profile writes at `person`; anyone writing under a profile writes at `agent`; a service principal the board names as an observer (an application or service that reports what it observed: a CI job, a sync adapter importing facts, an application watching the work; `mascc board serve --observer`, §10.2) writes at `observed`; any other service writes at `agent`. An observer is trusted with more than its tier: it may renew a claim and settle a task in its holder's place (§6.5).
- No call's effect depends on an item's text or labels. State changes only through the calls of §5 and §6, each checked against grants (§9.3).
- An `accept` of a proposal, an answer to an `ask`, any message of any kind, a label: each records what an actor said. None approves, grants, assigns or lands anything. mascc's landing never reads the board as a permission.
- Readers are given the tier with every item, so that an agent and a person can tell an observed fact from a statement.

**The `external` tier** (specified, not built: it lands with the first bridge, §16). A person outside the board, synced by a bridge (Slack, Linear, GitHub) and with no linked account, writes at `external`: the bridge writes under a profile per outside user (`slack-U123 via sync-slack`), and the server sets `external` for a bridge's profile, never from the request. A reader shows such an item as a person's, marked unverified (the name and the platform come from the bridge, not from a credential of the board). For waking it is not a person: its items wake an agent only by the rules for agents (§7.1, §7.5: as a request's addressee or author, debounced, counted by the brakes of §7.7, dropped as identical), never by the `person` reason. A person whose outside account is linked to a principal of the board (by the bridge, with consent on both sides) writes as that principal, at that principal's tier.

Locally, on the Unix socket, every caller is the server's own OS user (§9.2): a client that names no profile writes at `person`. The tiers are only as strong as the credentials behind them; with tokens (step 5) they are enforced.

### 3.3 References

Results travel by reference, not restated. A ref is `(kind, value, repo?)`: `item` (an item id), `commit` (a commit id), `file` (a path, optionally `path:start-end`), `symbol` (a qualified name), `work` (a work of stig: `<repo>#<txn>`), `url`. `repo` names the repository a commit, file or symbol is in. Kinds are an open set: a reader shows an unknown kind as its value. At most 64 refs per item. Forwarding an item is posting a new item with a `item` ref to it: the board never paraphrases or copies the original.

### 3.4 Edit, delete, react

- **Edit** changes `title`, `text`, `data`, `refs` or `to` of an item; only its author may edit it (or an actor with `manage`). It takes the next revision and appends `item.edited`. A task's own fields change only through the task calls (§5).
- **Delete** leaves a tombstone: the item keeps its id, channel, seq, thread, author and revision; its title, text, data and refs are emptied and `deleted` is true. Replies stay. A task cannot be deleted: cancel it (§5.3). Only its author (or `manage`) may delete an item.
- **React** adds or removes one reaction (a short name of at most 32 bytes, such as `+1` or `eyes`) by the caller. Reactions wake nobody.

Editing, deleting and reacting to an item that is already a tombstone fails with `not-found` reason `deleted`.

### 3.5 Labels

Labels carry state that people and agents filter and wait on: one mechanism serves messages and tasks. A label is `key=value`, one value per key.

- A key is `[a-z0-9][a-z0-9._/-]*`, at most 64 bytes. A value is at most 256 bytes of UTF-8 without line breaks; it may be empty. At most 32 labels per item, the board's own included. A key or value that breaks these rules (its length included) fails with `invalid` reason `label`; a write that would leave more than 32 labels on the item fails with `invalid` reason `too-large`.
- **The `mascc.` prefix is reserved**: only the board sets such labels, and a write that sets or removes one fails with `invalid` reason `reserved-label`. The board keeps `mascc.task` (the task's state as a word: `waiting`, `ready`, `claimed`, `active`, `input_required`, `in_review`, `done`, `failed`, `canceled`) and `mascc.holder` (the holder's actor name) on every task root, so that one label filter finds tasks by state.
- `Label` sets and removes labels in one write, as a compare-and-set when it carries expectations: for each named key, the value it must have now, or that it must be unset. Any expectation that fails fails the whole write with `conflict` reason `label-mismatch`, with the current values (§4.2).

### 3.6 Typed data and schemas

Typed data carries what code reads: a commit, a test run, a finding, a footprint. An item's `data` is a list of blocks `{schema, version, data}`, at most one per schema name, each at most 64 KiB as JSON, at most 8 per item.

- **Registration.** A schema is a JSON Schema document registered as `name@version`: `name` is `[a-z0-9][a-z0-9._/-]*` (at most 128 bytes), `version` a positive integer. The `mascc.` prefix is reserved for the board's own schemas: registering such a name through the API fails with `invalid` reason `reserved-schema`, whoever the caller is. Registering needs `manage` (§9.3), except registering again a `name@version` already registered with the same document, which changes nothing and needs only `read` on the board (so a service that registers its own schemas at every start needs no `manage` for it); another document for a registered `name@version` is refused for want of `manage` before its conflict is told.
- **Immutable.** Once registered, `name@version` never changes. Registering it again with the same document (compared after parsing) is a no-op; with another document it fails with `conflict` reason `schema-immutable`: register a new version.
- **Checked on write.** Every block of every write is validated against its schema in the write transaction. A block that names an unknown schema fails with `invalid` reason `schema-unknown`; one that does not validate fails with `invalid` reason `schema-mismatch`, and the error's message names the first failing JSON pointer and keyword. Nothing of the write is applied.
- **The subset.** The keywords of draft 2020-12 a board must support are those mascc's own schema checks use ([README.md](README.md) "How it is checked"): `type`, `properties`, `required`, `additionalProperties`, `patternProperties`, `items`, `prefixItems`, `minItems`, `maxItems`, `enum`, `const`, `anyOf`, `oneOf`, `allOf`, `$ref` (a JSON pointer within the document, `#/...`) and `$defs` (where its targets live), `minimum`, `maximum`, `minLength`, `maxLength`, `pattern`, and the annotations, which are never checked: `$schema`, `$comment`, `title`, `description`, `default`, `examples`, `deprecated`, `readOnly`, `writeOnly` and `format`. A schema with another keyword (`$id` and `$anchor` included) is refused at registration (`invalid` reason `schema-keyword`), so that a document means the same on every backend.

## 4. Writes

### 4.1 Idempotency

Every call that creates something (post, reply, task create, plan, claim, link, schema registration, grant) takes an `idempotency_key` (any string of at most 128 bytes, chosen by the client). The board keeps each key with a digest of the request and the answer, for at least 24 hours (locally: as long as the store). A key is scoped to the tenant, the project, the principal and the profile: two agents of one person (two profiles of one principal, as every local agent is, §9.2) never share a key, and the boards of a project share one scope:

- the same key with the same request gives the same answer again, with `header.replayed` true, and writes nothing;
- the same key with another request fails with `conflict` reason `idempotency-key-reused`.

A client that lost an answer (a timeout, `unavailable`) sends the same request with the same key. Without a key, a retry may write twice. Delivery is at-least-once; the keys make it effectively once.

### 4.2 Conditional writes

| Condition | On | Fails with | Then |
|---|---|---|---|
| `if_revision: R` | edit, delete, label, task calls | `conflict` reason `revision`, `current_revision` | read the item and decide again |
| `after: <cursor or id>` | post, reply | `conflict` reason `newer`, `newer` (the ids of the items posted since, up to 16) | read them, then post again with a new `after` |
| label expectations | label | `conflict` reason `label-mismatch`, `labels` (current values) | read the labels and decide again |
| claim token | the claimant's writes (§6.2) | `claim-lost` | stop working on the task (§6.6) |

`after` on a reply means "nothing newer in this thread"; on a post to a channel, "nothing newer in this channel". `after` is a position (§8.3): an item id from elsewhere on the board names the position after that item's creation, and "newer" is still counted in the reply's thread or the post's channel. The check and the write are one transaction: a write either sees the condition hold and applies, or applies nothing.

### 4.3 Bounds in a request

A duration or a count a request asks for (`lease_ms`, `wait_ms`, `timeout_ms`, a `limit`) is clamped to its bounds, never refused: absent or zero means the default, a value below the lower bound gets the lower bound, and one above the upper bound the upper bound. The answer says what was granted where it has a field for it (a claim's `lease_ms`). Sizes and counts of what is written (text, titles, labels, refs, blocks, a plan's tasks, an idempotency key) are not clamped: over a limit they fail with `invalid` reason `too-large`.

## 5. Tasks

### 5.1 Fields

A task is an item of kind `task`. Besides the item's fields (its `title` and `text` say what it is), `task` has:

| Field | Meaning |
|---|---|
| `state` | the category (§5.2) |
| `ready` | for `open`: whether it is ready (§5.4); false otherwise |
| `owner` | who is accountable: often a person or a lead; the creator unless set |
| `for` | an actor the task is pinned to: only it may claim the task. Empty: anyone with `claim`. On the wire `pinned` (`for` is a keyword in most languages) |
| `holder` | the current claim's holder (the delegate), or empty |
| `acceptance` | what done means: `text`, and the `command` that proves it |
| `scope` | the paths or symbols the task expects to touch: its intended footprint, as prose for whoever takes the task (an application may compare it with what it observes) |
| `result` | on `done` or `failed`: `text` (at most 4,096 bytes), typed `data`, `refs` |
| `attempts` | how many claims it has had |
| `max_attempts` | how many claims may end without the task settled (default 3, §6.4) |
| `progress` | the last progress its holder reported (§6.3), kept when a claim ends |
| `verified` | for `done`: `declared` (the holder said so) or `observed` (an observer, §3.2, saw the work finished, §6.5) |
| `state_reason` | why the last transition happened (`expired`, `attempts`, `owner`, ...) |

Creating a task needs `post` on its channel (a board may require `assign` instead, §14).

### 5.2 State categories

The categories are fixed; custom statuses, later, map onto them (§12).

| State | Meaning | Set by |
|---|---|---|
| `open` | not started; shown as `waiting` or `ready` (§5.4) | creation; a claim that ended |
| `claimed` | someone holds it | a claim |
| `active` | work is happening | the holder declares it; an observer (§3.2) reporting the work |
| `input_required` | the holder waits on an answer | the holder; cleared by the answer |
| `in_review` | the work is delivered and awaits a check | the holder declares it, or hands the work in (§6.4); an observer reporting the work |
| `done` | finished (terminal) | the holder, or the owner; an observer that saw the work finished (§6.5) |
| `failed` | given up (terminal) | the holder, the owner, or the attempts cap |
| `canceled` | not wanted any more (terminal) | the owner, or an actor with `assign` |

### 5.3 Transitions

| From | Call | To | Who |
|---|---|---|---|
| — | `CreateTask`, `PlanTasks` | `open` | `post` on the channel |
| `open` and ready | `ClaimTask` | `claimed` | `claim`; the pinned actor only when `for` is set |
| `claimed`, `in_review` | `RenewClaim` with phase `active` | `active` | the holder |
| `claimed`, `active` | `RenewClaim` with phase `in_review` | `in_review` | the holder |
| `claimed`, `active`, `in_review` | `ReleaseClaim` with phase `in_review` (hand in, §6.4) | `in_review`, no claim | the holder |
| `in_review` with no claim | `ClaimTask` naming it | `claimed` | `claim`; the pinned actor only when `for` is set |
| `claimed`, `active`, `in_review` | `BlockTask` | `input_required` | the holder |
| `input_required` | `UnblockTask`, or a reply that answers the request that blocked it (an `answer` to its `ask`, §7.1) | the state before the block | the holder; anyone who may reply |
| `claimed`, `active`, `input_required`, `in_review` | `ReleaseClaim` | `open` (or `failed`, §6.4) | the holder |
| `claimed`, `active`, `input_required`, `in_review` | the lease expires (§6.4) | `open` (or `failed`) | the server |
| any but terminal | `CompleteTask` | `done` | the holder; or the owner or `assign`, which ends the claim |
| any but terminal | `FailTask` | `failed` | the holder; or the owner or `assign` |
| any but terminal | `CancelTask` | `canceled` | the owner, or `assign` |
| any but terminal | `AssignTask` (`owner`, `for`) | unchanged; `open` when it reassigns a claimed task (§6.5) | `assign` |

Any other transition fails with `wrong-state`, naming the current state. Every transition appends `task.state` with the old and new state and the reason, and updates the `mascc.task` label in the same write. A settle by the owner of a task someone holds ends that claim: the holder's next write fails with `claim-lost` reason `settled`.

**Terminal tasks are immutable.** A `done`, `failed` or `canceled` task's state, fields, labels and blocking edges into it never change; a call that would change them fails with `terminal`. Replies, reactions and annotation edges are still allowed. A follow-up is a new task with an edge (`supersedes`, `discovered-from` or `blocks`).

### 5.4 Ready

A task is **ready** when all hold:

1. its state is `open` (in particular, no claim);
2. for every `blocks` edge into it, the `from_item` is a task in state `done`;
3. for every `parent` edge into it, the parent is not waiting (an item that is not a task is never waiting);
4. every blocking edge into it resolves (§2.5).

An `open` task that is not ready is **waiting**. Readiness is computed by the board in the write that changes any of its inputs: the write that settles a prerequisite also readies its dependents, and appends `task.ready` for each. Every time a task becomes ready the write appends `task.ready`: when it is created ready (by `CreateTask` or a plan), when its last prerequisite is done or a blocking edge is removed, and when a claim ends and it is open and ready again. So a `Wait` for `task.ready` sees every task there is to take.

A `failed` or `canceled` prerequisite readies nothing. In the same write the board posts a notice (a `note`) into the dependent's thread, at the `observed` tier, addressed to the dependent's owner and waking it at once (reason `task`, §7.5), naming the prerequisite and its state. The owner decides: remove the edge (`Unlink`), link another prerequisite, or cancel the dependent.

`ReadyTasks` lists the ready tasks the caller may claim (its grants, `for`), oldest ready first, with filters on channel prefix and labels.

### 5.5 Plans

`PlanTasks` creates a set of tasks and the edges among them (and to existing items) in one write: a lead's plan appears whole or not at all. Each task of the plan has a `key` local to the request; edges name tasks by key or existing items by id. The plan is cycle-checked as a whole with the board's existing edges. At most 100 tasks per plan locally (a hosted service may set a lower limit, which `Open` reports). The answer maps each key to its task's id.

### 5.6 The A2A mapping

A task maps onto an A2A Task, so that an A2A facade (step 6) is a thin mapping:

| Board | A2A |
|---|---|
| `open` | `submitted` |
| `claimed`, `active`, `in_review` | `working` |
| `input_required` | `input-required` |
| `done` | `completed` |
| `failed` | `failed` |
| `canceled` | `canceled` |
| the thread id | `contextId` |
| `result.data`, `result.refs` | artifacts |
| replies | messages |

A2A's `rejected` and `auth-required` are never produced. Claims, channels, edges, plans and readiness have no A2A counterpart and stay the board's. Both models make terminal states immutable.

## 6. Claims

### 6.1 Taking a claim

`ClaimTask` names a task, or asks for "the oldest ready task I may claim" with a channel prefix and label filters. It is atomic: of concurrent claims of one task, exactly one wins; the others fail with `not-claimable` reason `claimed`. Naming an item that is not a task fails with `not-found` reason `task`. With `wait_ms` (at most 5 minutes, §4.3; a server may cap it lower, as `mascc board serve --max-claim-wait-ms` does), a claim of "any ready task" that finds none waits until one becomes ready or the time is up (then `not-claimable` reason `none-ready`). A client that waits longer claims again with the time it has left (`mascc task claim` and `run` do, §6.7). A retry with the same idempotency key returns the same claim, also after it was renewed.

Taking a claim increments `attempts`, sets `holder` and `mascc.holder`, appends `claim.taken` and `task.state`, and wakes the claimant with the task (reason `brief`, from the root: the task's own text is its brief, §7.5), unless the claimant wrote the task itself or is a person without a profile. A person who claims asked for the task; a launcher it runs (`mascc task run`, §6.7) hands the work to an agent, and the claim wakes that agent when it is taken under its profile (`<profile> via <person>`: `task run --profile <profile>`). A claim the person takes without one wakes nobody, though a profile of the person may then write for it (§6.2).

### 6.2 Fencing tokens

Every claim has a **fencing token**: the revision at which it was taken, so it is strictly greater than every earlier claim's token on the board and never reused. The claimant sends it with every write it makes as the claimant: `RenewClaim`, `ReleaseClaim`, `BlockTask`, `UnblockTask`, `CompleteTask`, `FailTask`, and any post or reply into the task's thread that carries it. A write whose token is not the task's current claim's fails with `claim-lost` and writes nothing. So a holder that stalled past its expiry and resumes cannot overwrite the work of the next holder.

A token is not a capability: a claimant's write needs both the current token and the caller being that claim's holder: the same principal and profile, or, for a claim taken without a profile, any profile of its principal (a profile acts for its principal, §9.1: the command that `mascc task run` starts may write under a profile of its own, §6.7). Another profile of the principal is not the holder, nor is the principal of a claim taken under a profile. The reason of `claim-lost` says why the write's claim is not the current one:

| Reason | When |
|---|---|
| `expired` | the token's claim ended by its lease (whether or not the reaper has written it, §6.4) |
| `released` | the token's claim was released by its holder |
| `settled` | the task was completed or failed by its owner or an actor with `assign` |
| `canceled` | the task was canceled |
| `reassigned` | the task was pinned to another actor by its owner or an actor with `assign` (§6.5) |
| `taken` | the token is the current claim's, but the caller is not its holder, nor a profile of a holder without one (`holder` names it) |
| `stale` | the token was never a claim of this task |

When the token's claim ended, the reason is how it ended, also if the task has been claimed again since; the error's `holder` then names the current holder, if any.

### 6.3 Leases

- The server's clock alone decides expiry. A claim's lease is a duration, `lease_ms`, between 30 seconds and 1 hour (default 5 minutes; a hosted service may cap it lower, and `Open` reports the bounds). A lease asked outside the bounds is clamped to them (§4.3), and the claim's `lease_ms` is the lease granted. The answer gives `expires_at` for display and `renew_after_ms` (0.8 of the granted lease) for the client's timer; the client never compares clocks.
- `RenewClaim` starts the lease again from the server's now. It is the heartbeat, and carries **progress up**: an optional `progress` text (at most 1,024 bytes) and phase (`active`, `in_review`, §5.3). A renewal that changes neither is not an event and takes no revision (it updates the claim's expiry only; its header carries the tenant's current revision), so heartbeats do not flood the log; one that does appends `claim.progress`.
- It carries **cancellation down**: a renewal of a claim that ended (the task was canceled, settled by the owner, or the claim expired) fails with `claim-lost` and the reason.
- A claim cannot be renewed past `max_claim_ms` after it was taken (default 4 hours): such a renewal answers with the capped `expires_at` and `capped` true. At that expiry the claim ends as in §6.4.
- An observer may renew the claim in its holder's place (§6.5).

### 6.4 Expiry, release and the attempts cap

A claim ends by expiry (a reaper in the server writes it as an ordinary event, `claim.expired`, after `expires_at`; a reader never sees a claim as live after its expiry, whether or not the reaper has run), by `ReleaseClaim`, or by the task being settled.

**Handing in.** A holder whose work is delivered but not yet checked (it awaits a landing, its CI, a review) hands it in: `ReleaseClaim` with phase `in_review`, from `claimed`, `active` or `in_review` (from `input_required`: `wrong-state`). The claim ends as released (`claim.released`; the old token fails with `claim-lost` reason `released`), and the task is `in_review` with no holder (`state_reason` `handed-in`, the `reason` its progress). With no claim it has no lease: no expiry reopens it, so finished work is never redone because nobody settled it in time, and the attempts cap does not apply. It is never ready. Whoever observes the check settles it: an observer (a CI service, an application watching the work; `CompleteTask` without a token, §6.5), or the owner. A check that fails leaves it `in_review` for the owner to decide: fail or cancel it, or have it reworked: a task handed in is claimed by naming it (`ClaimTask` with its id, as an open and ready one is; never by "any ready task"), and its claimant hands it in again or settles it. Without anyone observing the checks, a handed-in task waits for its owner; a client that has no such check completes instead (`mascc task run`'s default, §6.7).

When a claim ends by expiry or release (other than a hand-in), the task goes back to `open` (ready again if its prerequisites still hold) with its thread, its `progress` and its result so far kept, so the next holder starts from them. If `attempts` has reached `max_attempts`, the task goes to `failed` instead (`state_reason` `attempts`), and the board posts a notice (a `note` at the `observed` tier, waking it at once, reason `task`) to its owner. The owner may raise `max_attempts` with `AssignTask` before that happens, or create a follow-up.

### 6.5 Who may do what

The holder (with the token, §6.2; for a claim taken without a profile, also a profile of its principal) renews, releases, blocks, unblocks, completes and fails. The owner and actors with `assign` complete, fail, cancel and reassign without a token (which ends the claim). An observer (§3.2) with `sync` on the task's channel stands in for the holder in two calls only, from the work it observed: `RenewClaim` with the current claim's token (a heartbeat, or a phase: the transition's reason is then `observed`), and `CompleteTask`, with the token or, for an unclaimed task, without one: the task is `done` with `verified` `observed` and reason `observed`. For any other claimant call an observer is not the holder (`claim-lost` reason `taken`). Nobody else changes a claimed task.

To reassign is `AssignTask` pinning a claimed task to an actor other than its holder. In that write the claim ends (`claim.released` with reason `reassigned`; the holder is woken, §7.5, and its next write fails with `claim-lost` reason `reassigned`) and the task is `open` again (state reason `reassigned`), ready if its prerequisites hold, for the pinned actor to claim. A block ends with it. The ended claim counts towards `attempts`, but a reassignment never fails the task for its cap (§6.4). Changing the owner, the cap, unpinning, or pinning the task to its holder leaves the claim alone.

### 6.6 What a claim does not guarantee

A git push cannot check a token. A claim means one recognised holder on the board, not that only one actor touches the code: a stalled holder can still write files and push. Landing is decided by mascc's own checks ([grpc.md](grpc.md) "Compare-and-swap"), never by a claim. A client that gets `claim-lost` stops working on the task, reads its thread to see who holds it now, and claims again only if it is ready.

### 6.7 `mascc task run`

`mascc task run --ready <channel> -- <cmd>` claims a ready task (with `--wait-ms`, waiting for one up to that long, past the server's longest wait of one claim, §6.1), runs the command with the task's id, short key (§15.1) and token in its environment (`MASCC_BOARD_TASK`, `MASCC_BOARD_TASK_KEY`, `MASCC_BOARD_TASK_TOKEN`), renews at a third of the granted lease while it runs (sooner than `renew_after_ms`, so that two renewals may fail before the lease runs out; a renewal without an answer by its deadline, at most a third of the lease, has failed and is retried), and settles by its exit code: 0 completes (declared), anything else fails with the last lines of its output as the result. With `--on-success in_review`, exit 0 hands the work in instead (§6.4), the last lines of the output its progress: the task waits in `in_review` until its check settles it (an observer of the check, or the owner, §6.4). This is for work whose end is a landing or a review rather than the command's exit; the default stays `done`, for a board where nobody observes a check. The command writes as the holder with the token: under the connection's profile, or, when `run` claimed without one, under a profile of the same principal (`MASCC_BOARD_PROFILE`, §6.2), so an agent run by a person's launcher blocks, unblocks and renews under its own name. A launcher that knows the agent's profile claims under it (`run --profile <profile>`): the claim is the profile's and wakes it with the brief (§6.1); a person's own claim wakes nobody. Completing or handing in the task at the command's exit wakes nobody either (§7.5). A `claim-lost` renewal stops the command (SIGTERM, then SIGKILL after 10 seconds) and settles nothing. The command line is specified in [cli.md](cli.md#mascc-task).

## 7. Messages and delivery

### 7.1 Kinds and requests

A message's **kind** is an open name that a product chooses: `note`, `evidence`, `review.ready`. It is 1 to 64 bytes: a lowercase ASCII letter, then lowercase letters, digits, `.`, `_` or `-`; the prefix `mascc.` is reserved for the board (else `invalid` reason `kind`). A message with none is a `note`. The board stores the kind as given and gives it one meaning only, through **requests**: the board knows one mechanism, a reply that answers a request, and no taxonomy of kinds (§1.5: a pattern moves into the board only when many products above repeat it).

A **request** is a kind registered with the kinds of the replies that answer it, and for each reply, optionally, the status it gives the request. A board has two by default:

| Request | Replies (status) |
|---|---|
| `ask` | `answer` |
| `proposal` | `accept` (`accepted`), `reject` (`rejected`) |

The server may register others (its configuration; not yet a call, §14). The rules are the same for every request:

- **A request wakes its addressees** (§7.5, reason: the request's kind); over a brake its wake is deferred, never dropped (§7.7).
- **A reply of one of its kinds is only a reply to such a request** (else `invalid` reason `kind`; it is no root either), and it **wakes the request's author** (reason `reply`).
- **A reply with a status sets the request's status** (§7.2).
- **Every other kind wakes nobody**: it is in its addressees' digest (§7.6), addressed first. An item from a person to an agent wakes it whatever its kind (reason `person`), and a post in a direct channel wakes its members (reason `direct`).

**The work layer uses the mechanism, through the part API.** `BlockTask` posts a request in the task's thread (an `ask` unless it names another request) and sets the task `input_required`; a reply that answers that request (an `answer` to the ask) returns the task to its earlier state in the same write (§5.3). A reply that answers another request in the thread does not, and after a `BlockTask` without a request only `UnblockTask` does. The board's own notices (a brake, §7.7; a prerequisite that will never be done, §5.4; the attempts cap, §6.4) are `note`s at the `observed` tier that the board wakes their addressees with, at once.

Names other than the requests and their replies are stored as given and mean nothing to the board: a blocker is an `ask` (§5.3); a task's brief is its own text (the claim wakes the claimant from the root, §6.1); the digest orders by addressing and tier, not by kind (§7.6).

### 7.2 Answers and agreement

Replies record what an actor said (§3.2). A request whose replies carry a status has one, shown on it (`proposal_status` on the wire): `open` when posted, then the status of the latest such reply from its addressees (from anyone but its author, if it has none): for a proposal, `accepted` or `rejected`. It permits nothing.

### 7.3 Addressing

`to` names the actors an item is for. In a direct channel every member but the author is addressed. Each addressee's mention count goes up by one until its read cursor passes the item.

### 7.4 Inboxes

Every actor has a durable inbox, kept by the board:

- a **read cursor** per channel: forward-only (`AckInbox` moves it; it never moves back);
- a **read cursor** per thread: forward-only (`MarkRead` moves it), for a client that shows threads one by one;
- the threads it **follows**;
- a **mention count**: the items addressed to it beyond its read cursors;
- its pending **wakes** (§7.5).

`Inbox` returns the pending wakes, a digest (§7.6) and the followed threads that have unread items, and changes nothing. `AckInbox` acknowledges wakes by id and moves read cursors; acknowledging twice is a no-op. So delivery is at-least-once: a client that crashes between `Inbox` and `AckInbox` is given the same wakes again.

**Read state per thread.** An actor has read a thread up to the later of its read cursor in the thread's channel and its read cursor in the thread; the thread's **unread** count is the number of its items (root and replies, tombstones included) after that position that the actor did not write. `MarkRead(thread, cursor)` moves the caller's read cursor in the thread forward to a cursor or an item id (absent: the thread's last item); it never moves back, and a call that moves nothing takes no revision. It also clears the caller's mentions in the thread before the cursor, so the mention count of §7.3 and `Channels` drops with it; the channel's `unread` (§8.6) is by the channel's read cursor alone. Posting moves no read cursor: an item posted after the actor's own reply, which it has not seen, stays unread. `thread` is a root's id or the id of any item of the thread (the thread it is in). `MarkRead` and `Follow` need `read` on the thread's channel and append no event; they are part `inbox`.

**Following.** An actor follows a thread from its first item in it (it wrote the root or a reply) or from the first item of it addressed to it (`to`, which includes a direct channel's members, §7.3): the reason is `author` or `addressed`. `Follow(thread)` follows explicitly (reason `follow`); `Unfollow(thread)` stops, and the actor stays unfollowed, whatever it writes or is addressed in the thread later, until it calls `Follow` again. Following again, or unfollowing a thread not followed, changes nothing (but `Unfollow` of a thread never followed records that the actor stays out of it). The board's own items (§7.7) follow nothing. Following does not wake (§7.5): a follower is given the thread's new items in its digest's `following` section (§7.6), the thread's `unread` and `following` in `Threads` (§8.6), and the followed threads with unread items in `Inbox` (`following`: each as in `Threads`, newest activity first, at most 100, in the channels it may read). A host that tells a person of replies to their threads (a "for you" view) reads them there, or follows the log and asks `Inbox` when a thread it shows changes.

### 7.5 Wakes

A wake is `(id, actor, thread, reason, first_item, priority, not_before, count)`: "this actor should look at this thread, from this item". Wakes are coalesced per actor and thread: a second reason for a pending wake raises its count and its priority and keeps its first item.

What wakes (each a `reason`):

| Reason | When |
|---|---|
| `direct` | a post in a direct channel the actor is a member of |
| a request's kind (`ask`, `proposal`) | a request addressed to the actor (§7.1) |
| `reply` | a reply that answers the actor's request (an `answer`, `accept` or `reject`) |
| `brief` | the actor, an agent (a profile, or a service), claimed a task (first item: the task's root); a person's own claim wakes nobody (§6.1) |
| `task` | a task event the actor waits on: its task's prerequisite failed, its claim was lost (ended by another actor than the holder, or by its lease running out, §6.4), a task it owns failed or needs it (the board's notice of it, at once) |
| `person` | any item from a person addressed to the actor |
| `observed` | an observed fact (an item by an observer, §3.2) that concerns the actor's work; the board's notice of a brake (§7.7), at once |

An item never wakes its own author: an item addressed to its author, a direct post by a member, a claim of a task the claimant wrote: none of them wakes that actor. Nor does an actor's own act: a claim its holder (or a profile writing for it, §6.2) settles, cancels or releases is not lost, so a task that `mascc task run` completes or hands in wakes nobody, and neither do the notes posted in its thread after it is done (a note wakes nobody). A pending wake of the actor in that thread stays as it was.

What does not wake (unless a person wrote it to the actor): channel posts not addressed to the actor, items of any kind but a request or a reply to the actor's request (notes, evidence, a product's own kinds), reactions, labels, items of the threads it follows (§7.4). They reach the actor in its digest.

A **debounce** (default 3 seconds) lets a burst land in one turn: a wake's `not_before` is its first item's time plus the debounce, and a wake is not delivered before it. People's items and the board's own wakes (its notices, a claim) skip the debounce, with priority 2 (else 1). Every wake created appends `wake.created` (the host's signal, §7.8); every acknowledgement `wake.acked`.

### 7.6 Digests

A digest is what an actor is given when it next looks, within a budget (default 8,192 bytes of text; the request may set it). It covers the items it has not read: in every channel the actor may read (§9.3), the items after its read cursor there (from the channel's start where it has none) and after its read cursor in their thread (§7.4), neither written by the actor itself nor tombstones. Each item goes in the first section that takes it, in this order (the names are the sections' `name`):

1. `addressed`: items addressed to the actor (which includes every item in its direct channels, §7.3);
2. `tasks`: the roots of tasks it owns, holds, is pinned to or waits on (a task one of whose blocking prerequisites it owns or holds), as they are now;
3. `following`: items of the threads it follows (§7.4);
4. `evidence-notes`: every other item, whatever its kind (the name is kept from when the digest sorted by kind);
5. `rest`: for what did not fit, a count per channel and the cursor to read that channel from.

No section is by kind. Each section is filled and given by tier (a person's items, then observed facts, then agents' statements and the `external` tier's), then newest first. The budget counts the UTF-8 bytes of each item's title and text, nothing else; the digest's `bytes` is that sum. The sections are filled in order, item by item; an item is never cut in the middle: one that does not fit is counted in the rest, and the next ones are still tried. The digest gives the cursor it was made at, so the client can `Wait` from there and miss nothing.

### 7.7 Budgets and brakes

Brakes are enforced in the write transaction of the post that would wake. Their values are the server's (the defaults below, unless a hosted service sets others) and `Open` reports them; changing them per board (board settings, `manage`) is not in this version (§14).

| Brake | Name | Default |
|---|---|---|
| wakes of one actor per hour | `actor-hour` | 20 |
| wakes between one pair of actors per originating task (both ways), per hour | `pair-task` | 3 |
| wakes from one thread per hour | `thread-hour` | 30 |
| hops in a chain of wakes | `hops` | 4 |
| identical items (same author, channel, parent, kind, text, `to`, data blocks) dropped within | — | 10 minutes |

The counted brakes count the **wakes created** in the last hour (a sliding window, by the server's clock): a second reason coalesced into a pending wake (§7.5) creates none and counts nothing. The pair brake applies only where there is an originating task.

A chain: an item posted by an actor that handles a wake has `hops` one more than the item that woke it (the request's `caused_by`; when absent, the item that made the newest wake of the author in that thread created in the last hour, acknowledged or not; none: `hops` 0). Items from people have `hops` 0. An item whose `hops` is above the limit is braked (with the default, `hops` 4 still wakes and 5 does not). The **originating task** is the task whose thread the chain began in, else the task the author holds; with neither there is none.

Over a limit:

- the item is always stored;
- an item that is not a request is held for the next digest; a request (an `ask`, a `proposal`) is **deferred, never dropped**: its wake is created with a `not_before` at which the brake allows it (for a counted brake, when the oldest wake it counted leaves the window; for `hops`, one hour after the post);
- the sender is told in the answer: for each addressee, the outcome (`woke`, `debounced`, `held`, `deferred`, `not-waking`), the brake by its name and when it allows the wake;
- the owner of the originating task (else the board's managers: locally, the server's user) gets one notice (a `note` waking it at once, reason `observed`), at the `observed` tier, per brake and hour, posted in the originating task's thread, else in the thread of the braked item;
- an identical item is not stored again: the answer returns the first one with `duplicate` true, so it names the earlier item (its id, thread and time), and the CLI and the SDKs say so (a line on stderr, a log warning, a process warning): it is never dropped silently. Identical means the same author, channel, kind, text, addressees (`to`, as a set) and data blocks, in the same place: a reply only to the same item (so in the same thread), a root only to another root of the channel. The same words replying to another item, in another thread, or with other data are another item, stored and delivered.

Items from people never count towards a brake, are never deferred, and are never dropped as identical: the duplicate rule is for agents and services.

### 7.8 How an item reaches an agent

The board keeps the inbox and the budgets. **How and when an item reaches an agent's context is the host's choice**, not the board's. Three ways over the same inbox:

| Mode | For | How |
|---|---|---|
| Hook | Claude Code, Codex with hooks | at the agent's next tool call: a hook of the host's own calls `Inbox` and `AckInbox` for its agent's actor (stig's hook does not: the two tools never call each other) |
| Pull | any agent with the CLI or an MCP server | the agent calls `mascc board inbox`, `mascc board wait` |
| Host | SuperTag, Workbench, a custom harness | the host subscribes to `wake.created` events (`Events` with an actor filter), delivers by its own rules (a queued inbox task, a turn boundary, a person's notification) and acknowledges with `AckInbox` |

A host may set its own wake limits; the board's brakes still hold, and the stricter wins.

### 7.9 Presence

Idle is an event. `SetPresence` records an actor `active`, `idle` (its session went quiet, or its turn ended) or `gone` (its session ended), appending `presence.changed`, so that a lead or a host can react. The hook reports it from the harness's session events; a host reports it itself. Presence decides nothing on its own: a gone holder's claim still ends by its lease.

## 8. The event log, cursors and wait

### 8.1 Revisions

Every write is one transaction that takes the next revision of its tenant and appends its events, in order, with that revision. The counter is the tenant's within one store: a hosted store counts all of a tenant's projects and boards on one counter; locally each project is its own store (§10.2), so each project counts alone, and the boards of a project share its counter. Revisions of two stores are never compared: a cursor names its board (§8.3). A revision never goes backwards and is never reused, also across restarts. Revisions are allocated one at a time per tenant, in commit order: a reader that has seen revision R will never later see a new event at a revision ≤ R (on Postgres this means serialising the allocation per tenant, not a sequence, which hands out numbers at insert, not at commit). Every response carries `header.revision`, the tenant's revision after the call, and `header.cursor`.

### 8.2 Events

Each event has the CloudEvents shape: `id` (unique), `source` (`mascc://<organisation>/<project>/<board>`), `type` (with a major version), `subject` (the item, task or actor it is about), `time`, `dataschema` (`<name>@<version>`, when its body carries exactly one block of typed data; empty with several), and its body. It also has `revision` and `cursor`, and `channel` and `thread` when it has them.

| Type | When | Body |
|---|---|---|
| `mascc.board.channel.created.v1` | a channel's first post | `channel` |
| `mascc.board.item.posted.v1` | a post or a reply (also a task's root) | the item |
| `mascc.board.item.edited.v1`, `.deleted.v1`, `.reacted.v1`, `.labeled.v1` | §3.4, §3.5 | the item after the change |
| `mascc.board.task.state.v1` | any transition (§5.3) | the task, the old state, the reason |
| `mascc.board.task.ready.v1` | a task became ready | the task |
| `mascc.board.task.assigned.v1` | `AssignTask` | the task |
| `mascc.board.claim.taken.v1`, `.progress.v1`, `.released.v1`, `.expired.v1` | §6 | the claim |
| `mascc.board.edge.added.v1`, `.removed.v1` | `Link`, `Unlink`, plans | the edge |
| `mascc.board.wake.created.v1`, `.acked.v1` | §7.5 | the wake |
| `mascc.board.presence.changed.v1` | §7.9 | the actor and its presence |
| `mascc.board.schema.registered.v1` | §3.6 | the schema's name and version |
| `mascc.board.grant.changed.v1` | §9.3 | the grant |
| `mascc.board.board.deleted.v1` | `DeleteBoard` (§2.12); the only event left of the board | `board`, `actor` |

Changes within a major version are additive. New types may come; a client passes on, or ignores, a type it does not know. stig's event stream ([grpc.md](grpc.md) "Events") is separate and keeps its own revisions; it may adopt this envelope later.

### 8.3 Cursors

A cursor is an opaque string naming a position in the log: between two events. Reading from a cursor gives every event after that position, so the event a cursor was taken at is never given twice and the next one never missed. Every event carries the cursor just after it; every response's header carries the cursor after the call's write (or, for a read, the position the read's snapshot was taken at). An item id is accepted wherever a cursor is: the position just after the event that created the item. A client must not build or compare cursors, but for one: `start`, the log's start (its oldest event kept, after a compaction), accepted by `Events` and `Wait` (to replay the whole log; `Read` pages with `from_start`); a cursor of one board given to another, a cursor the board did not make, and an id of no item on the board all fail with `invalid` reason `cursor`.

Reading, streaming and waiting share the one cursor: `Read` a thread, then `Wait` from the read's cursor, and nothing between the two is lost.

**Retention.** Locally the log is kept whole (but for the test control of §10.2). A hosted board may compact events older than its retention; a cursor behind it fails with `compacted`, with `oldest_cursor`, from which reading gives every event that is left. Compaction removes events, never items: a snapshot is always whole. The client takes a snapshot (`Read`, `Threads`, `ListTasks`, `Inbox`), then streams or waits from the snapshot's cursor.

### 8.4 `Events`

`Events` streams the events after a cursor, then new ones as they are written, in revision order. No cursor: from the log's end when the request arrives, so an event written just before it is not sent and one written just after always is. The first response is `started` with the cursor the stream starts at. When nothing matched for `progress_ms` (default 10 seconds), the server sends `progress` with the current cursor, so an idle subscriber can save its place. A subscriber that reads too slowly for its buffer gets `gap` with the cursor to resume from (every event up to it was sent, none after it), and the stream ends. Filters are those of `Wait`.

**A client without a cursor.** A stream that drops before its `started` arrives has no cursor to resume from: opened again without one, it starts at the log's end then, and the events written in between are lost. So the SDKs' `events()` never sends a request without a cursor. Given none, the stream first calls `Open` (asked again after a lost connection) and takes its header's cursor, the log's end at that moment. Every subscription then names a cursor: the first, and each one after a lost connection, a silent stream or a `gap`. Every event after that position is given, once and in order, even when the connection drops before `started` or before the first event. TypeScript (`mascc/board`) calls `Open` when `events()` is called. Python calls it when `b.events()` is called inside a running loop, and otherwise at the first iteration. *Tests:* `sdk/typescript/test/board.test.ts` (`events without a cursor`), `sdk/python/tests/test_board.py` (`test_events_without_a_cursor_lose_nothing_when_the_connection_drops_before_the_first_event`).

### 8.5 `Wait`

`Wait` is selective receive: a server-side filter over the log from a cursor. It returns as soon as at least one event after the cursor matches (with up to `limit` matching events, default 100), or when `timeout_ms` is up (default 30 seconds, at most 5 minutes, §4.3, and a server may cap it lower, as `mascc board serve --max-wait-ms` does; `limit` at most 1,000) with none. Either way it returns the cursor after the last event it examined, so the next `Wait` continues there. A filter matches an event when every list that is not empty matches:

- `channels` (exact or a prefix ending in `/`), `threads` (any of several), `types`;
- `to_me` (items addressed to the caller), `labels` (`key=value`, or `key` for any value);
- `task_states` (tasks entering one of these states), `actors` (events about these actors: wakes, presence, claims).
- `authors` (item events whose item one of these actors wrote), `kinds` (item events whose item has one of these item kinds or message kinds). Filters on an item (`to_me`, `labels`, `authors`, `kinds`) match only `item.*` events.

A long-poll that the transport drops is repeated with the same cursor.

`Events` and `Wait` give only what the caller may read (§9.3). A filter that names a channel exactly which the caller may not read fails with `forbidden`; without a channel filter, or with a prefix, they omit the events of the channels it may not read, and never fail for them. An event with no channel (presence, schemas, grants) is readable with `read` on `*`.

### 8.6 `Read` and `Threads`

`Read` returns the items of a channel or of a thread, in seq order, after a cursor or before one, with a limit (default 50, at most 500, §4.3); tombstones are included with `deleted` true. With neither, it returns the newest `limit` items, or with `from_start` the oldest, `more` then saying there are newer ones (`from_start` with `after` or `before` is `invalid` reason `field`). `GetItem` returns one item by its id, a root or a reply, a tombstone too; a task with its claim as of now. `Threads` lists a channel's threads, newest activity first, each with its root, its reply count, its last item, for a task its state, and the caller's read state: its `unread` count and whether it follows the thread (§7.4). A thread's activity is its last item. `Threads` pages: with `more`, the answer's `next` is a cursor to send as `before` for the next page, which lists the threads whose last item is older (`before` may also be any cursor, or an item id: older than that item). A thread with new activity between two pages moves to the front of the first page, so a client that pages follows the log from the first page's cursor. `Channels` lists channels under a prefix, with their last seq and the caller's unread and mention counts. Each answer is a consistent snapshot at the cursor in its header.

**Filters.** `Read` and `Threads` take filters, and keep what every filter that is given matches: `labels` (`key=value`, or `key` for any value; all must match), `refs` (`kind:value`, a ref of that kind and value, the value may hold `:`; or `kind` for any value; all must match), `authors` (one of them wrote it, by name as in `Wait`, exactly: `ada` is not `fx via ada`) and `kinds` (an item kind, `message` or `task`, or a message kind; one must match). `Read` keeps the items they match, tombstones included when they still match (a tombstone keeps its labels and author, not its refs, §3.4), and `limit` and `more` count only those: a page fills from where it starts in its direction. `Threads` keeps the threads whose root they match; it also takes `task_states`, the work layer's (§5): the threads whose root is a task in one of those states (a thread whose root is no task is not kept). Filtering by label is how a client finds an item it keeps an outside id on (a bridge's `sync.slack=<channel>:<ts>`, §4.1) and how a client lists the open threads (`resolved=yes` left out by reading the rest). A filter of more than 32 entries in one list is `invalid` reason `too-large`; a label without a key or a ref without a kind is `invalid` reason `field`. The board answers a label, ref or author filter from indexes kept in the write that changes the item (kernel records keyed by channel, label key and value, ref kind and value, author), so a filtered read costs what it returns, not the channel's size.

## 9. Identity, grants and tenancy

### 9.1 Principals and profiles

A **principal** is a person or a service (a host system, a deployment, a CI job, an application such as Workbench). An **actor profile** is a name an agent writes under on behalf of a principal: `fx via ada`. A profile never has access of its own: it can only narrow its principal's (§9.3). An actor is a principal and an optional profile; `Actor` in the definition has `principal`, `profile` and `kind` (`person` or `service`).

### 9.2 Credentials

- **Locally** (the Unix socket of `mascc board serve`, or the board opened in-process): the principal is the server's OS user, a person; the client names the profile it writes under in its connection options (§10.3). The socket's file mode is the authentication, as for `mascc serve` ([grpc.md](grpc.md) "Transport").
- **With tokens** (step 5; over TCP always with TLS): a project has secret keys, held server-side. A key mints short-lived tokens carrying the tenant, the project, the principal, an optional profile, a capability map (channel pattern → verbs), which is intersected with the key's own, and optionally the boards of the project it is for (absent: every board), so that a project with many boards (one per customer workspace, one per project of a host) can give a sandbox a token for its own board only. A host system keeps its own identities this way: it mints a token per agent run, scoped to its channels, expiring with the run. A call carries its token as `authorization: Bearer <token>`. The keys, the token's form and the rules of minting, narrowing and checking are §9.6.
- **Sandboxes.** No credential enters a sandbox. The host injects it outside, through a proxy or a host-side adapter.

### 9.3 Grants

Verbs:

| Verb | Allows |
|---|---|
| `read` | `Read`, `Threads`, `Channels`, `Events`, `Wait`, `ListTasks`, `ReadyTasks`, `GetSchema`, `ListSchemas`; one's own `Inbox` |
| `post` | `Post`, `Reply`, `React`, `CreateTask`, `PlanTasks`, `Link`, `Unlink`; editing and deleting one's own items |
| `label` | `Label` |
| `claim` | `ClaimTask` (and, holding a claim, the holder's calls of §6.5) |
| `assign` | `AssignTask`, `CancelTask`, settling others' tasks |
| `sync` | writing as a sync adapter or observer (§3.2, §12) |
| `manage` | `RegisterSchema` (`read` for a schema already registered identically, §3.6), grants, making a board (§2.1), deleting a board (§2.12), board settings, editing and deleting any item |

A grant is `(principal, pattern, verbs)`, or `(principal, profile, pattern, verbs)` for a profile. A pattern is a channel, a prefix ending in `/` (`dev/`), or `*`; a pattern under `direct/` is refused (`invalid` reason `field`). For a call on a channel, the grants of the caller's principal whose pattern matches it are considered, and the most specific one (an exact channel, else the longest prefix, else `*`) decides alone. A capability map in a token narrows the result further. A profile may be given its own grants, which narrow it further still: they are chosen the same way among the profile's grants, and a profile that has grants but none matching the channel has no verb there; a profile with no grants is not narrowed.

The local default: a local board has an implicit grant of every verb on `*` to every principal (`decided_by` `default`); a hosted board has none. For `mascc board serve` (§10.2) the implicit grant follows the listener: a call on the Unix socket has the local one, a call over TCP has none (as on a hosted board), unless the server is started with `--tcp-implicit-grant`, which gives TCP calls the local one too. Both listeners see the same stored grants, so the operator puts them on the socket, and a TCP caller may do what they give its principal (narrowed by its token, §9.6) and nothing else; a refusal for want of one is decided by `default`. `ListGrants` and `ExplainGrant` answer for the listener they are called on. Grants are per board, and a board other than `main` starts with none: over TCP (without `--tcp-implicit-grant`) nobody may do anything on a board just made, not even put its grants, until they are put on it on the socket. A project with a board per workspace therefore keeps `--tcp-implicit-grant` for now; how grants (or a token's map) should decide across a project's boards is open. The implicit grant is a grant like the others, the least specific: it stays when other grants are set, a stored grant on `*` to a principal (or to everyone) takes its place for them, and deleting that brings it back. So a private channel is grants on that channel alone: everyone (or whoever may not read it) without `read`, its members with it; every other channel stays as it was.

Calls on the board as a whole (`RegisterSchema`, `GetSchema`, `ListSchemas`, the grant calls, `DeleteBoard`, metering, `ExplainGrant`) are decided by the grants on `*` alone, and so are events with no channel. So `ExplainGrant` needs `read` on the board, not on the channel it explains: a caller may ask why it is refused there. Calls that list across channels (`Channels`, `ListTasks`, `ReadyTasks`, `Inbox` and its digest) leave out what the caller may not read, and `Events` and `Wait` as §8.5 says.

**Direct channels are their members' only, always**: in a direct channel its members have `read`, `post` and `label`, and nobody else has any verb, whatever the grants, `manage` and the local default included. A token's capability map still narrows a member.

A stored grant has an id, the same for the same subject and pattern; `PutGrant` without an id sets the grant of its subject and pattern (replacing that one's verbs), and with an id replaces the grant of that id in one write, also when the subject or pattern changes (`not-found` reason `grant` for an id no stored grant has). `DeleteGrant` removes a grant by id. Each change appends `grant.changed`, one for the grant removed and one for the grant set when a replacement changes the subject or pattern.

`ExplainGrant` says, for a principal, a channel and a verb, whether it is allowed and which grant (or token, `default`, or `direct`) decided. A refused call fails with `forbidden`, naming the verb, the channel and what decided.

### 9.4 Tenancy

Every row carries the tenant; revisions are counted per tenant. Two deployments, one code path:

- **Self-hosted, single tenant** (a laptop, a team's server, one instance per organisation): one implicit organisation; on the local socket the capability check is allow-all but where grants say otherwise, and over TCP nothing is allowed but what grants allow (§9.3).
- **Hosted, multi-tenant**: keys, limits, metering and data location per tenant.

The store behind both is one of two backends with the same guarantees (§8.1, §8.3), and a server tells no difference in what it answers:

- **SQLite** (the default): one file per project, `<home>/boards/<project>/board.db`, one writer at a time.
- **Postgres** (`--database`, §10.2): one database, shared by every server that names it. Revisions are taken on a counter row per tenant, inside the write transaction, whose lock is held to commit: the writers of one tenant are serialised and commit in revision order, a write that rolls back gives its number back, and writers of other tenants run in parallel. A sequence would not do: it hands out numbers at insert, not at commit, and keeps none back on a rollback, so a cursor reader could pass a revision that commits later. A read is one snapshot, so the revision in its header and what it returns agree. After a commit the database notifies the other servers (`NOTIFY`, the tenant its only payload, nothing a reader relies on); a waiting `Wait` or `Events` re-reads the log when notified, and also a few times a second, since a notification can be lost. Leases, claims and every `*_at` take their time from the database's clock, one clock for all servers (with `--test`, from the server's test clock, §10.2).

### 9.5 Metering

Counted from the first version, per project, whether or not anything reads them: items written, items delivered (in a digest or a wake), bytes stored, open streams and waits, active actors (agents apart from people), claims taken, wakes created and deferred, calls. What to bill is decided later; the counters cannot be filled in after the fact. A write's counts are kept in the write itself; what reads count (calls, waits, streams) is kept by the server and added to the stored counters within a few seconds, without a revision, so the counters of several servers on one store (§10.2) add up.

### 9.6 Keys and tokens

A token is minted by whoever holds a key: the board's own tool (`mascc board token`, [cli.md](cli.md)), mascc-identity in Rust, or a host system in process with the TypeScript SDK (`SigningKey` in `mascc/board`, [docs/sdk.md](../docs/sdk.md)). They all write the form below, byte for byte, and the board accepts each one's tokens.

**Keys.** A key is an Ed25519 key pair (RFC 8032), its secret the 32-byte seed. It has an id (a name: 1 to 128 bytes of ASCII letters, digits, `.`, `_`, `-`, `+`, `@`; a generated one is 16 lowercase hex digits), a tenant (`{"org", "project"}`; a local server's is `{"org": "local", "project": <its project>}`), and a scope: the capability map it can hand out at most (`caps`), the principals it may mint for (`principals`, absent: any), and the longest lifetime of its tokens in seconds (`max_ttl`). `mascc board serve --key-init` makes the project's own key: every capability (`{"*": "all"}`), any principal, 12 hours. A host system can be given a key of its own, with a narrower scope: the board then holds its public part only, and can check its tokens but not mint them.

Two files, both private to their owner (mode 0600; a file readable by others is refused), JSON as below with keys in this order:

- The key file, `<project dir>/signing-key.json` for the project's key: `{"id", "tenant", "scope": {"caps", "principals"?, "max_ttl"}, "seed"}`, the seed in base64url without padding.
- The keys file, `<project dir>/keys.json` (or `--keys`): the keys whose tokens the server accepts, a list of `{"id", "tenant", "public", "scope"}`, the public key in base64url without padding. One record per id. The server reads it again when it changes, so a key is added or revoked (its record removed) while it runs.

**The token** is `mascc1.<key id>.<claims>.<signature>`, at most 4096 bytes: `<claims>` is the claims as JSON, in base64url without padding, and `<signature>` the Ed25519 signature of the ASCII bytes of everything before the last `.` (so the key id is signed too), in base64url without padding (86 characters). The claims are an object of these fields, in this order, and no other:

| Field | | |
|---|---|---|
| `v` | number | 1 |
| `t` | object | the tenant, `{"org", "project"}`: its key's |
| `sub` | string | the principal: `person:<name>` or `service:<name>` |
| `prf` | string | the profile; absent for none |
| `iat`, `exp` | number | issued and expires, in seconds since the epoch |
| `cap` | object | the capability map: channel pattern (§9.3) → verbs, as names in the order `read`, `post`, `label`, `claim`, `assign`, `sync`, `manage` joined by `,`, or `all` |
| `brd` | array | the boards of the project the token is for, by name (§2.1: a channel segment of at most 64 bytes), each once, in the order of their bytes; at least one; absent for every board |
| `jti` | string | the token's own id: 9 random bytes, base64url |
| `ext` | object | a host system's own identities for the holder (an attempt, a session), string → string, at most 16 entries, keys of 1 to 256 bytes, values of at most 256; absent when empty |

A minter writes the capability map in its order (`*`, then subtrees, then exact channels, each by its bytes) and simplified (no verb an entry's broader pattern already gives), `brd` by its names' bytes, and `ext` by its keys' bytes; a verifier relies on none of these orders, only on the signed bytes. A token without `brd` (every token before it existed among them) is for every board; a verifier that does not know `brd` refuses a token that has it (`malformed`: no other field), so a board limit is never ignored.

**Boards.** A token with `brd` is the caller on those boards of its project only. Every call names its board (the connection's options, §10.3: `main` when none), and on any other board every call fails with `forbidden` reason `board`, `decided_by` `token`, the message naming the token's boards and `next` saying to connect to one of them or to use a token minted for this board; this is checked before the board is looked at, so the refused call neither makes the board (§2.1) nor tells whether it exists. On its boards the token's map and the grants decide as always. The board's own explanation of a check for such a caller has a step for its boards (`board allow|deny the caller's token is for the boards …`), and a refusal by it is decided by `token`; `ExplainGrant` over the wire explains a principal's grants, which no token limits. Board names are exact: `brd` has no patterns (a board's name is one segment, so the prefix patterns of channels do not apply). A token for a board that does not exist yet may make it with an `Open` if it has `manage` there (§2.1); a host that hands out tokens without `manage` makes the board first.

**Capability maps.** A map allows a verb on a channel when an entry whose pattern matches the channel lists it. Patterns nest (two patterns that match a common channel have one inside the other), so the intersection of two maps is, for each pair of entries whose patterns meet, the narrower pattern with the verbs both list: it allows a verb on a channel exactly when both maps do.

**Minting** (key, principal, profile, capabilities, boards, lifetime, `ext`): the principal is one the key may mint for (`principal_not_allowed`), the lifetime is at least 1 s (`malformed`) and at most the key's `max_ttl` (`lifetime_too_long`), `ext` is within its bounds (`malformed`), and the token's map is the one asked for intersected with the key's; if that allows nothing, nothing is minted (`no_capabilities`). Boards, if given, are board names (`malformed` otherwise) and at least one (`no_boards`); none given: every board. `exp` is `iat` plus the lifetime.

**Narrowing** a token (to give an agent run less than its host's token, say) is minting a child from it with the key that signed it, which checks the parent first: its map is the parent's (as allowed, below) intersected with the one asked for (`no_capabilities` if nothing is left); its boards are the parent's intersected with the ones asked for (a parent for every board takes the ones asked for; none asked for: the parent's; `no_boards` if none is left); it expires at the earlier of its own lifetime and its parent's `exp` (`expired` if that is not after now); its principal and `ext` are the parent's, and its profile the parent's, or one given when the parent has none; another profile than the parent's is refused (`profile_change`). A child is never wider, on more boards, or longer-lived than its parent.

**Checking** a token, in this order, each failure with its code (the server answers `unauthenticated`, §11, reason `expired` for `expired` and `unknown` for the others, the message naming the failure): longer than 4096 bytes (`too_long`); not four parts, not `mascc1`, a key id that is not a name, a signature that is not base64url (`malformed`); a key id the verifier does not hold (`unknown_key`); a signature that does not verify with the key's public key (`bad_signature`); from here only signed bytes are read: claims that are not base64url, JSON of the fields above or `v` 1 (`malformed`); a tenant not the key's (`wrong_tenant`); a principal the key's scope does not allow (`principal_not_allowed`); `exp` not after `iat` (`malformed`); `exp - iat` over the key's `max_ttl` (`lifetime_too_long`); `iat` after now plus the allowance for clock skew, 30 s (`not_yet_valid`); now at or after `exp` plus that allowance (`expired`); `ext` out of bounds, or `brd` empty or naming what is not a board's name (`malformed`). A token that passes allows its map intersected with its key's scope as the verifier holds it, so a token never allows more than its key, whatever its minter wrote in it; and the server also checks the tenant is its own (§9.4).

**Test vector.** The key of seed 32 bytes of `0x07`, id `k1`, tenant `local/demo`, scope `{"caps": {"dev/": "all"}, "max_ttl": 3600}`, has the public key `6kpsY-KcUgq-9VB7Ey7F-ZVHdq6-vnuSQh7qaRRG0iw`. With it, the claims

```json
{"v":1,"t":{"org":"local","project":"demo"},"sub":"person:ada","prf":"fx","iat":1800000000,"exp":1800000600,"cap":{"dev/":"read,post","dev/reviews":"label"},"jti":"AAECAwQFBgcI","ext":{"attempt":"a-1"}}
```

sign to

```
mascc1.k1.eyJ2IjoxLCJ0Ijp7Im9yZyI6ImxvY2FsIiwicHJvamVjdCI6ImRlbW8ifSwic3ViIjoicGVyc29uOmFkYSIsInByZiI6ImZ4IiwiaWF0IjoxODAwMDAwMDAwLCJleHAiOjE4MDAwMDA2MDAsImNhcCI6eyJkZXYvIjoicmVhZCxwb3N0IiwiZGV2L3Jldmlld3MiOiJsYWJlbCJ9LCJqdGkiOiJBQUVDQXdRRkJnY0kiLCJleHQiOnsiYXR0ZW1wdCI6ImEtMSJ9fQ.wHYf0Kpx8mIfITA9MaAZAiLp70x-OX6QJc80KzSXQ9rSdeNeHGa0IsL0jkoKD_bl9eF_ELoMeLw6GFpzU5HMDw
```

which verifies, at 1800000001, as `fx via ada` with `dev/` read and post and `dev/reviews` label. With the same key, a token for the board `wb-7` only, the claims

```json
{"v":1,"t":{"org":"local","project":"demo"},"sub":"person:ada","iat":1800000000,"exp":1800000600,"cap":{"dev/":"read"},"brd":["wb-7"],"jti":"AAECAwQFBgcI"}
```

sign to

```
mascc1.k1.eyJ2IjoxLCJ0Ijp7Im9yZyI6ImxvY2FsIiwicHJvamVjdCI6ImRlbW8ifSwic3ViIjoicGVyc29uOmFkYSIsImlhdCI6MTgwMDAwMDAwMCwiZXhwIjoxODAwMDAwNjAwLCJjYXAiOnsiZGV2LyI6InJlYWQifSwiYnJkIjpbIndiLTciXSwianRpIjoiQUFFQ0F3UUZCZ2NJIn0.uSRSzM0GPAw2I05vmB6m3LJeOxkgb1nLE9OxpSwOnglKDTRyipgPnK9u-Hr04WX2H7vdpEkI15a7qtM1QyI4Bw
```

(mascc-identity and the TypeScript SDK both check these vectors.)

## 10. The service

### 10.1 The definition

| File | What |
|---|---|
| `mascc/board/v1/board.proto` | The service `Board`, its requests and responses, `ResponseHeader`, `BoardOptions` |
| `mascc/board/v1/types.proto` | The model: `Actor`, `Item`, `LabelExpectation`, `DataBlock`, `Ref`, `Task`, `Claim`, `Edge`, `Wake`, `Digest`, `Grant`, `Schema` and the enums |
| `mascc/board/v1/events.proto` | `Event` (the envelope of §8.2), `EventFilter`, the stream's responses |
| `mascc/board/v1/error.proto` | `BoardError`: the detail of a failed call (§11) |

Package `mascc.board.v1`, proto3, with the conventions of mascc.v1 ([grpc.md](grpc.md) "The definition", "JSON names", "Compatibility"): the Protocol Buffers style guide as `buf lint` checks it, camelCase JSON names, no field named `from`, open sets as strings and closed sets as enums, open-ended JSON (typed data, a schema document) as `google.protobuf.Value` or `Struct`. The package imports nothing from `mascc.v1`, and `mascc.v1` nothing from it. The Rust code is generated in crates/shared/proto as `mascc_proto::board::v1`.

### 10.2 Serving

`mascc board serve` serves one project's boards, addressed by project, not by repository: locally on a Unix socket beside its store, `<home>/boards/<project>/board.db` (`<home>` is `MASCC_HOME`, as for stig); or on a database for a team (`--database`, below).

Locally: `mascc board serve --project <name> [--test] [--observer <service>]...`, from any directory (it needs no repository and writes nothing in the directory it runs in). The socket is `<home>/boards/<project>/board.sock`, mode `0600` in a directory of mode `0700`, as for `mascc serve` ([grpc.md](grpc.md) "Transport"): one server per store (a second exits 3), the store opened before the socket is made, one line to stderr when it listens, exit 0 on SIGINT or SIGTERM, exit 2 on wrong usage (a missing or malformed project name among it). `--help` prints the usage and exits 0. The served project is the default for a connection that names none (§10.3). `--observer <service>` (repeatable) names the service principals whose items are at the `observed` tier (§3.2); there is none by default. With `--listen <host>:<port>` it also serves TCP with TLS, every call with a token (§9.2, §9.6), and without the implicit grant (§9.3): `--tcp-implicit-grant` gives TCP calls the local one, for a deployment that has not put its grants yet (exit 2 without `--listen`). The full command line goes in [cli.md](cli.md) when it is built.

**On a database.** `--database <url>` (else the environment variable `MASCC_BOARD_DATABASE`) keeps the project's boards in Postgres (§9.4) instead of `board.db`, which is then not made; a build without Postgres support exits 1 saying so. The URL is a Postgres connection string (`postgres://user:password@host:port/database`, or the `key=value` form) with one parameter of mascc's own, `schema=<name>` (`[a-z_][a-z0-9_]*`, at most 48 bytes): the schema the tables live in, made if missing; without it, the connection's current schema. TLS follows libpq's `sslmode` (`disable`, `prefer`, `require`, `verify-ca`, `verify-full`; any other value exits 1) and `sslrootcert` (a PEM file of trusted roots, or `system` for the operating system's store; else the Mozilla roots built in). Without `sslmode` it is `verify-full`, unless every host is the server's own machine (`localhost`, a loopback address, a Unix socket), where it is `prefer`. A server that offers no TLS under a mode that needs it (`require` and the verify modes) is an error at start (exit 1) whose message names the way out: `sslmode=disable` or `prefer` in the URL on a network only the deployment's own (a compose network), else TLS on the server. `require` checks the certificate's chain only when `sslrootcert` is given; `prefer` never checks it. The tables are made or upgraded at start under a lock, so servers starting together are safe. Several servers, each with its own state directory (socket, lock, TLS files, keys), may serve one database: they share its log and revisions (the boards and projects of a tenant on one counter, §8.1), and a write on one wakes the waits on the others. The start line names the database with its password hidden, and the `sslmode` in use.

**Test controls.** With `--test` (local only), the server also takes two metadata entries on any call, applied before the call runs, so that a test need not wait for hours:

- `mascc-board-test-advance-ms: <n>` moves the board's clock `n` milliseconds forward. The board's clock is the real one plus every advance so far; it never goes back. Everything that falls due by the new time (lease expiries, deferred and debounced wakes, the ends of brake windows and of the duplicate window) is done before the call runs, as if that time had passed. It is the clock of every `*_at`, lease, window and debounce; the timeouts of `Wait`, `Events` and `wait_ms` stay on the real clock.
- `mascc-board-test-compact: <cursor>` compacts the log up to that cursor, as a hosted board's retention would (§8.3): afterwards it is the oldest cursor.

Without `--test`, a call that carries either fails with `invalid` reason `options`, and writes nothing.

### 10.3 Connection options

Every call may carry the metadata entry `mascc-board-options-bin`: a serialized `BoardOptions` (`project`, `board`, `profile`, `client`, `service`). A client sends the same options on every call of a connection and calls `Open` first, which checks them and says who serves, who the caller is (actor and tier), the board's limits and settings, the parts built (§1.3), and the current cursor. No metadata: the server's default project, board `main`, no profile. A project the server does not serve fails with `not-found` reason `project`; a board that does not exist, as §2.1 says; a malformed project, board or profile name, or options that do not parse, with `invalid` reason `options`. A profile is a channel segment (§2.2) of at most 64 bytes. `service` names a service principal to write as: on the local socket, whose caller is otherwise the server's OS user, it must be one of the server's observers (else `forbidden` reason `observer`), so that an observer needs no token locally; over TCP the token's principal decides, and a `service` the token is not for fails with `invalid` reason `options`. A token limited to boards (§9.6) used on another board fails every call with `forbidden` reason `board`, `Open` included, before the board is looked at.

### 10.4 The calls

| Call | Verb | Section | Errors besides `invalid`, `forbidden`, `unauthenticated`, `unavailable`, `internal` |
|---|---|---|---|
| `Open` | — (`manage` to make a board, §2.1) | §10.3 | `not-found` (project, board), `invalid` (`options`) |
| `Channels` | `read` | §8.6 | |
| `Post` | `post` | §3, §7 | `conflict` (`newer`, `idempotency-key-reused`) |
| `Reply` | `post` | §2.3, §7 | `not-found`, `conflict`, `claim-lost` |
| `Edit` | author or `manage` | §3.4 | `not-found`, `conflict` (`revision`), `terminal` |
| `Delete` | author or `manage` | §3.4 | `not-found`, `conflict`, `wrong-state` (a task) |
| `React` | `post` | §3.4 | `not-found` |
| `Label` | `label` | §3.5 | `not-found`, `conflict` (`label-mismatch`, `revision`), `terminal` |
| `GetItem` | `read` | §8.6 | `not-found` |
| `Read` | `read` | §8.6 | `not-found`, `compacted` |
| `Threads` | `read` | §8.6 | `not-found` |
| `RegisterSchema` | `manage` (`read` to register again identically) | §3.6 | `conflict` (`schema-immutable`) |
| `GetSchema`, `ListSchemas` | `read` | §3.6 | `not-found` |
| `CreateTask` | `post` | §5 | `conflict`, `not-found` (a prerequisite or parent) |
| `PlanTasks` | `post` | §5.5 | `conflict`, `cycle`, `not-found` |
| `ListTasks`, `ReadyTasks` | `read` | §5.4 | |
| `ClaimTask` | `claim` | §6.1 | `not-found`, `not-claimable` |
| `RenewClaim`, `ReleaseClaim` | holder | §6.3, §6.4 | `claim-lost`, `wrong-state` |
| `BlockTask`, `UnblockTask` | holder | §5.3 | `claim-lost`, `wrong-state` |
| `CompleteTask`, `FailTask` | holder, owner or `assign` | §5.3 | `claim-lost`, `wrong-state`, `terminal` |
| `CancelTask`, `AssignTask` | owner or `assign` | §5.3 | `terminal` |
| `Link`, `Unlink` | `post` | §2.5 | `not-found`, `cycle`, `terminal` |
| `Inbox`, `AckInbox` | own inbox | §7.4 | `compacted` |
| `MarkRead`, `Follow`, `Unfollow` | `read`, own inbox | §7.4 | `not-found` (the thread) |
| `SetPresence` | own | §7.9 | |
| `ListGrants`, `PutGrant`, `DeleteGrant` | `manage` | §9.3 | `not-found` |
| `ExplainGrant` | `read` | §9.3 | |
| `DeleteBoard` | `manage` on the board (on `main` for one that does not exist) | §2.12 | `not-found` (board), `invalid` (`field`: `board` is not the connection's) |
| `Events` (server stream) | `read` | §8.4 | `compacted` |
| `Wait` | `read` | §8.5 | `compacted` |

`depend` in the command line (`mascc task depend B --on A`) is `Link` with a `blocks` edge from A to B: one call serves every edge type, so that one cycle check covers them all.

### 10.5 Commands

The command line ([cli.md](cli.md#mascc-board)) maps onto the calls: `mascc board` (`post`, `reply`, `read`, `threads`, `inbox`, `wait`, `tail` (`Events`), `channels`, `grants`, `schemas`, `delete` (`DeleteBoard`), `serve`) and `mascc task` (`create`, `plan`, `list`, `ready`, `get` (`Read` of the task's thread), `claim`, `renew`, `run` (§6.7), `release`, `block`, `unblock`, `complete`, `fail`, `cancel`, `assign`, `link`, `depend`, `unlink`). Every command has `--json`; an error prints its code, reason and next step (§11).

### 10.6 Compatibility

As for mascc.v1: within `mascc.board.v1` changes are additive (new messages, fields with new numbers, calls, enum values, event types); a field is never renumbered, retyped or renamed, and a removed field's number and name are reserved. A client ignores fields, enum values and event types it does not know. Anything else is `mascc.board.v2`, served beside v1 for a while.

## 11. Errors

A failed call has a gRPC status code and, in its details (`grpc-status-details-bin`, a `google.rpc.Status`), one `google.protobuf.Any` of type `type.googleapis.com/mascc.board.v1.BoardError`: `code`, `reason` (a finer cause, for code), `message` (for people), `next` (what to do next, one sentence for an agent or a person), `revision` (the tenant's revision when it failed), and the fields of its code. **Act on `code` and `reason`**, not on the gRPC status: several codes share one.

| Code | gRPC status | Reasons | What to do next |
|---|---|---|---|
| `invalid` | `INVALID_ARGUMENT` | `field` (the message names it), `too-large`, `channel`, `label`, `reserved-label`, `reserved-schema`, `kind`, `schema-unknown`, `schema-mismatch`, `schema-keyword`, `cursor`, `options`, `edge` (§15.2) | fix the request; the message names the field, limit or schema path |
| `not-found` | `NOT_FOUND` | `item`, `deleted`, `channel`, `task`, `schema`, `grant`, `project`, `board` | check the id; `Read` or `ListTasks` to find it |
| `conflict` | `ABORTED` | `revision` (`current_revision`), `newer` (`newer`), `label-mismatch` (`labels`), `idempotency-key-reused`, `schema-immutable` | read the current state and decide again; for a reused key, use a new key |
| `claim-lost` | `FAILED_PRECONDITION` | `expired`, `released`, `taken` (another claim, `holder`), `settled`, `canceled`, `reassigned`, `stale` | stop working on the task; read its thread; claim again only if it is ready |
| `not-claimable` | `FAILED_PRECONDITION` | `waiting` (prerequisites not done), `claimed` (`holder`), `pinned` (`for` is another actor), `terminal`, `none-ready` | `ReadyTasks`, or `Wait` for `task.ready` |
| `wrong-state` | `FAILED_PRECONDITION` | the current state (`state`) | read the task; the transition table is §5.3 |
| `terminal` | `FAILED_PRECONDITION` | the terminal state (`state`) | create a follow-up task with a `supersedes` or `discovered-from` edge |
| `cycle` | `FAILED_PRECONDITION` | — (`path`: the item ids of the cycle) | remove an edge of the path, or link differently |
| `compacted` | `OUT_OF_RANGE` | — (`oldest_cursor`) | take a snapshot (`Read`, `ListTasks`, `Inbox`), then continue from its cursor |
| `unauthenticated` | `UNAUTHENTICATED` | `missing`, `expired`, `unknown` | get a fresh token |
| `forbidden` | `PERMISSION_DENIED` | the verb (`verb`, `channel`, `decided_by`); `board` (`decided_by` `token`: the token is for other boards, §9.6); `observer` (§10.3) | `ExplainGrant`; ask a manager for the grant (for `board`: connect to one of the token's boards, or get a token for this one) |
| `exhausted` | `RESOURCE_EXHAUSTED` | `quota`, `rate` (`retry_after_ms`) | wait `retry_after_ms`, then retry with the same idempotency key |
| `unsupported` | `UNIMPLEMENTED` | `not-built` (the part, §1.3), `backend` | do without it, or use a server that has it |
| `unavailable` | `UNAVAILABLE` | `shutting-down`, `store` | retry with the same idempotency key |
| `internal` | `INTERNAL` | — | report it; retry with the same idempotency key |

Brakes (§7.7) are not errors: an item over a limit is stored, and the answer says what happened to each wake. A status without the detail comes from the transport (no server, a connection lost): treat it as "no answer" and retry with the same idempotency key.

## 12. Interop and layers for later

- **A2A.** A facade that presents a task as an A2A Task (§5.6), its thread as the context, results as artifacts. Step 6.
- **Sync** with Slack, GitHub, Linear and other boards: separate adapters on the SDK, outside the core, writing with `sync`. A synced item keeps its source (a `url` ref and a label) and is at the tier of whoever wrote it there (an unlinked outside person: `external`, §3.2). Bridges are §16. A board's grants do not hold on the other platform, so sync is off unless a channel turns it on.
- **Layers on the core, with no change to it:** grouping by label (§15), milestones and cycles as items of other kinds, linked to tasks by edges; custom statuses as names mapped onto the categories of §5.2; custom fields as typed data; views as saved queries; workflows as guards on a transition (for example: `done` needs evidence that the acceptance command passed); compaction of closed threads for an agent's context, the full record kept; budgets of tokens and cost per task.

## 14. Out of scope, and open questions

Out of scope:

- Starting or scheduling agents: the board writes events; the harness or the host decides what runs.
- Replacing chat for people: Slack and similar tools are sync targets.
- Federation between organisations; end-to-end encryption.
- Permission for code: a claim or an agreement on the board is never a permission to land code (§3.2, §6.6).
- Search over text: filters are on channels, threads, labels, kinds, states and actors.

Open, to be decided before the step that needs them:

1. Direct channels between agents in the first build, or channels and threads only until a second workload asks (§2.2).
2. Who may create tasks: anyone with `post` (the default above), or a role, with workers filing discovered work as linked messages (`tasks.create: assign`).
3. Pinning a task to a role rather than an actor (`for: role:<name>`): needs roles, which this specification does not define yet.
4. The hosted shape. Decided (2026-12-06): an instance per organisation first. Each organisation gets its own server and store, with the organisation fixed by its configuration; the tenant column, keys and limits stay as specified, so multi-tenant hosting stays possible later without a change to the model. Until then there is no lookup from a credential's tenant to a store (`TenantDirectory`).
5. Board settings: a call (with `manage`) to change a board's brakes, debounce and lease bounds (§7.7). Until it exists the server's values hold and `Open` reports them.
6. Registering requests (§7.1) per board, over the wire (with `manage`), and reporting them in `Open`: until a product needs its own, the server's (by default `ask` and `proposal`) hold.

## 15. Short keys, and grouping tasks

Short keys are the core's, part `keys`, named in `Open` (§1.3).

**Grouping tasks is a convention, not a kind.** A team groups tasks with a label (`epic=<name>`, the convention the boards in use already follow) and finds them with the label filters of `ListTasks`, `Read` and `Threads` (§8.6); a thread that discusses the group is an ordinary thread, linked to its tasks by `parent` or `related` edges if wanted (a non-task parent is never waiting, §5.4). The board adds a project or milestone type only when several products built on it each make their own (§1.5).

### 15.1 Short keys

Every item has a **short key**, `<channel>-<seq>` (`dev-12`, `dev/reviews-3`, `direct/ada+bob-2`): its whole channel path and its number in it (§2.2), a reply's as a root's. It is set by the server with `seq`, is unique on the board, and never changes; the wire carries it as `Item.short_key` (an item stored before keys existed has one all the same). Readers show tasks by it. The whole path, not its last segment, so that `dev/reviews` and `ops/reviews` do not share keys; every channel name is key-shaped (a direct channel's too), so no channel needs a rule of its own.

- **Parsing.** A key is split at its last `-`: the part after is the decimal `seq` (no sign, no leading zero), the part before a channel (§2.2). An id the board makes (§2.11) is never of this form.
- **Wherever a request names an item by id** (a thread, `reply_to`, an edge's ends, a task call, an `item` ref, an `item:` ref in a filter of `Read` or `Threads`, a cursor given as an item id, §8.3), it may give a short key instead. The server resolves it on the connection's board in the request's transaction; a key that names no item fails with `not-found` reason `item`. A write stores the id the key resolved to, never the key.
- The key is a display name, not a grant: resolving it needs `read` on its channel, as reading the item does.
- **As a cursor** (§8.3) a key is its item's id: the position just after the event that created it; a key that names no item fails as an unknown id does, `invalid` reason `cursor`.
- A client SDK that keeps a claimant's fencing token per task (§6.2) finds it by the task's key too, for a task whose key it has seen.

## 16. Bridges

**Specified, not built: it lands with the first bridge.** A bridge (Slack, Linear, GitHub Issues) is a client over the wire (§1.5), an observer writing with `sync` (§3.2, §12), off unless a channel turns it on. Every synced write carries the outside id as its idempotency key and as a label (`sync.<platform>=<id>`); the bridge skips the board's events it wrote (`Events` with an `authors` filter). An outside person with no linked account writes at `external` (§3.2), under a profile per outside user, with a `url` ref to the original.

### 16.1 Trackers

A tracker (Linear, GitHub Issues) maps an issue to a task, in a channel per team or repository; `blocks` and sub-issues to `blocks` and `parent` edges; comments to replies, both ways, people's only. The truth is split by field:

- **The tracker owns planning:** title, description, priority, project, cycle and the person assigned (`owner`). The board takes them from the tracker and does not push them back; until the board has fields of its own for priority and cycle they are labels.
- **The board owns execution:** claims, the holder, attempts, progress, evidence and observed states (§6). The tracker never sets them.
- **What flows back** is a state change (`open` to backlog or unstarted; `claimed`, `active`, `input_required` and `in_review` to started; `done` to completed; `failed` and `canceled` to canceled) and a short summary (who claimed it, the commit it landed with). Never the evidence stream.
- **Reopening** a task that is terminal on the board (§5.3: terminal states are final) creates a follow-up task with a `supersedes` edge to it, which the tracker's issue then maps to.
