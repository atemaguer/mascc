# Findings

A **finding** is a problem that stig detected while validating a transaction (one agent's work in one workspace). `mascc check`, `mascc prepare` and `mascc land` produce findings; the hook turns some of them into warnings for agents.

Every finding has a **kind**. Each kind except the notification-only ones is also a **rule** (as in ESLint): the policy gives the rule a level (`spec/policy.md`). The JSON form of one finding is `spec/schemas/finding.json`.

"Target" means the integration branch (usually `main`). "Snapshot base" is the target commit the work started from, or the last one it merged.

## Kinds

| Kind | Rule | Text name | Severities it can have |
|---|---|---|---|
| `ww` | yes | write-write conflict | high, medium, low |
| `stale_read` | yes | stale read | high, medium, low |
| `write_skew` | yes (`direction`: `incoming` or `outgoing`) | write skew | high |
| `phantom` | yes | phantom | medium, low |
| `dirty_read` | yes | dirty read | high, medium |
| `read_version_mismatch` | yes | read version | high |
| `isolation_violation` | yes (`violation`: `cross_workspace` or `shared_workspace`) | isolation violation | high, medium |
| `opaque` | yes | coverage | info |
| `checkpoint` | no: notification only | | |
| `landing` | no: notification only | | |
| `refresh` | no: notification only | | |
| `subscription` | no: notification only | | |
| `duplicate` | no: notification only | duplicate work | high, medium |

The rule ids are exactly: `ww`, `stale_read`, `dirty_read`, `write_skew`, `read_version_mismatch`, `phantom`, `isolation_violation`, `opaque`. A finding printed by `check` or `land` MUST have one of them as `kind`.

`checkpoint`, `landing`, `refresh`, `subscription` and `duplicate` are never printed as findings. They exist only as the `kind` of a row in the store's `notification` table (`spec/store.md`) and as warning text in the hook output:

- `checkpoint`: a good point to commit (`automation.boundaries: "assisted"`), or mascc committed for the agent (`"autonomous"`).
- `landing`: what the background readiness probe or background landing found (`automation.landing`).
- `refresh`: mascc merged the target into the workspace, or would have but the merge is not clean (`automation.sync`).
- `subscription`: another work changed a file, or a word or name, the agent's task or agent subscribed to (`signals.subscriptions`, [policy.md](policy.md) "Signals").
- `duplicate`: another open work is writing the same new code ("`duplicate` (duplicate work)" below).

## Fields

The fields of a finding in `check --json` (`transactions[].findings[]`) and `land --json` (`results[].blocking[]`). Both use the same object.

| Field | Type | Always | Meaning |
|---|---|---|---|
| `kind` | string | yes | The kind (table above). |
| `severity` | `"high"` \| `"medium"` \| `"low"` \| `"info"` | yes | How likely the problem breaks the code. Fixed by the kind and the case (each rule below). |
| `level` | `"error"` \| `"warn"` | when a policy was read | The rule's level for this finding, after `min_severity` ("Levels and blocking"). A finding at `"off"` is not printed at all. |
| `txnId` | integer | yes | The transaction that was validated. |
| `path` | string \| null | yes | The file, relative to the workspace root. null for a finding about the whole transaction (`opaque`, `isolation_violation` `shared_workspace`). |
| `lines` | `[start, end]` \| null | yes | This transaction's lines, 1-based, inclusive, in snapshot-base line numbers. null when not known. |
| `otherLines` | `[start, end]` \| null | yes | The other side's lines, the same way. |
| `precision` | `"lines"` \| `"symbol"` \| `"names"` \| `"file"` \| `"unknown"` | yes | How the overlap was judged: by line ranges, by symbol (name and facet), by the names of a file without a parser (headings, links, keys: [policy.md](policy.md) "The names rule"), by file only, or not at all. |
| `live` | boolean | yes | true when the other side is uncommitted work in another workspace (`check --live`); false when it is the target. |
| `other` | object \| null | yes | The other party. Keys, each optional: `commits` (full commit ids on the target), `txnId`, `sessionId`, `workspace` (where the other work is: its workspace's locator; for a git worktree, its root). null for `opaque`. |
| `callIds` | integer[] | yes | This transaction's tool calls involved (ids in the store's `call` table). May be empty. |
| `message` | string | yes | One line of English for people. Its wording is **not** part of the contract. |
| `symbols` | string[] | no | Symbols involved, each `<name> (<facet>)`. Facets: `signature`, `body`, `signature+body`, `returns`, `new`, and for a read of unlanded changes `read` (the SDK's `read`, a Read inside the other workspace) or `warning` (shown in a warning). |
| `defPath` | string | no | The file that defines the symbol (`read_version_mismatch`, `dirty_read` from a read of unlanded changes, `write_skew` outgoing). |
| `diff` | string[] | no | A short diff of the changed definition (`-old`, `+new` lines) (`read_version_mismatch`, `write_skew`). Shown with `check --verbose` and in `--json`; never in the message. |
| `callers` | `{path, line, text}[]` | no | `write_skew` outgoing only: the calls on the target that use the old form. `line` is 1-based. |
| `direction` | `"incoming"` \| `"outgoing"` | `write_skew` only | See `write_skew`. |
| `violation` | `"cross_workspace"` \| `"shared_workspace"` | `isolation_violation` only | See `isolation_violation`. |

There is **no** `asOf` field (no time or target revision of the judgement on the finding itself; `check --json` has the target tip per transaction in `snapshot.targetTip`). (`check --json` does add `asOf` today: [gaps.md](gaps.md#findings).) There are no other fields; a consumer SHOULD ignore unknown fields so that new ones can be added.

## Rules

Each paragraph says when the rule fires and with which severity. The examples use the conformance scenario (crates/conformance `src/scenario.rs`): `pkg/geo.py` defines `area(w, h)`, `pkg/report.py` calls it, `pkg/price.py` defines `price(x)` that returns `x + 5`. Alice works in workspace `a`, Bob in workspace `b`; both started from `main`.

**Files git ignores** (`git check-ignore` in the workspace the file is in: build output such as `target/`, `node_modules/`, `dist/`; a tracked file is never ignored) are nobody's uncommitted work. No rule here judges a change to one: there is no `ww` and no `stale_read` on them, in `check` or as a live warning (a work's write of a file its workspace ignores is told to no one; a peer's write of a file the peer's workspace ignores is not told to a reader), and reading one in another workspace is no `isolation_violation` (below).

### `ww` (write-write conflict)

The transaction changed lines of a file that the target (or, with `--live`, another open transaction's uncommitted workspace) also changed since the snapshot base. The first change to land wins. **high** when the changed line ranges overlap; **low** when both changed the same file in disjoint lines (git can likely merge it, but review the combination); **medium** for a live overlap known only at file level. With `landing.ww: "symbol"`, two sides that only *added* new definitions at the same place give a **low** finding with precision `symbol`, and the landing keeps both.
Example: Alice and Bob both change `return w * h` in `pkg/geo.py`; Bob lands first. Alice's `check` reports `ww` high on `pkg/geo.py`, `lines: [5,5]`, `other.commits` = Bob's commit.

### `stale_read` (stale read)

The transaction read code (Read, a Grep result) that the target has changed since. **high** when the transaction writes and uses a symbol whose signature changed (or, judged by lines, when lines it read changed and it has writes); **medium** when only a body it uses changed, or the transaction only reads; **low** when the target changed the file outside the lines read. A read by search alone (the hits of a Grep or a Glob; the file never opened with a read, nor written) is weaker evidence than a read of the file: such a stale read is at most **medium**, its message ends with ` (you only searched it: a search's hits, not a read of the file)`, and `check`'s text folds all of them into one line (`medium  N files you only searched changed on <target> since (a search's hits, not reads: <files>)  [stale_read]`); the same cap applies to a live warning of a change to a file the agent only searched. Also: the transaction read a version that is neither the snapshot base nor the target (its own edits, or before a rebase): **high** if a symbol it uses changed since, else **medium** (precision `file`). The landing's validation (`land`, `check`, `prepare`) reports `stale_read` only when `landing.reads` is `snapshot` or `read-committed`; under the default `read-set`, `read_version_mismatch` replaces it for files it could parse (and `write_skew` incoming on a signature, and `dirty_read`). `check` and `prepare` still print the replaced findings, with `level: "warn"` (they never block).
What clears it: a later read of the target's version of the file (after the target is brought in), or a merge of the target into the workspace that brought that version in (mascc's automatic sync, or the agent's own `git merge`/`git rebase`; the sync's message names what it changed, and the `read_version_mismatch` rule counts it the same way), with no line of the transaction's change that uses a changed symbol written before that read or merge. A written line rests on the newest read of the file before it, so a re-read alone does not clear lines written earlier, however correct they are. The finding's text and fix hint MUST say so: bring the target in if not done, read the file again, then rewrite the lines that use what changed. (A committed `stale_read` warning may be up to 600 characters to hold this; other warnings 300.)
Example: Alice reads `pkg/geo.py` and adds a call `geo.area(w, h)`; Bob lands `area(w, h, unit)`. Alice's `check` reports `stale_read` high on `pkg/geo.py`, `symbols: ["area (signature+body)"]`.

**Stale reads of other text files** (a file without a parser, with `landing.stale_reads` `symbol` or `symbol-strict`, the default; `lines` keeps the line rule). The landing check follows the file's names, not its lines alone. A line of the transaction's change, in any file, **refers to** the file only through a name the file defines, in a defining position: a Markdown heading's anchor, a key of a settings file, and in code a definition by its shape (`fn x`, `def x`, `function x`, `class X`, `struct X`, `enum X`, `trait X`, `interface X`, `type X`, `mod x`, …, or an assignment at the top level of the file; not a local variable inside a body). A word the file only uses (a crate path like `mascc_stig_lang`, a method like `as_str`) is not a reference to it. A definition of code is referred to only from code of the same language, and from prose and settings ([policy.md](policy.md) "names"); an item of an `impl Trait for Type` block (`fn drop` of `impl Drop for Flock`) is the trait's, so removing it removes no name. Such a name is **removed or renamed** only when the target's version of the file no longer has it: a heading or a key it no longer defines, a name of code it no longer spells anywhere. A name a hunk's removed lines had but the file still has (an expression moved into a helper, a local renamed in one function) is not removed.
Which files can block on names, and why: **Markdown, settings files (JSON, YAML, TOML, INI) and plain text**. There a heading or a key is found exactly, and a link or a setting's path names it whole, so "your line names what main no longer has" is right (on the recorded text sweeps, every block was correct). **Code in a language without a parser** (Rust, Go, Java, C, …) **never blocks on names**: its definitions and uses are found by shape only, and a word in a line can be a crate, a method of another type or a local that only shares the name (mascc's own landing of branch-coord, txn #151, was rejected twice for such words). It is reported at warn. Parsed code (Python, TypeScript, JavaScript) follows its own rule above, and overlapping lines block for every file.
So a stale read of a Markdown, settings or plain-text file is **high** (blocking) when a line of the change still refers to a name that the target's change of the file removed or renamed, and to no definition the file still has; for code without a parser the same is **medium** (`… which main removed or renamed; mascc has no parser for this language, so it does not block: check those lines`). Else it is **medium** when the read held changed lines (`… — your change does not refer to a name that changed (it can land; check the text)`), **low** when it did not; precision `names`, `symbols` the names referred to. What clears it: no line of the change still referring to a removed name. Re-reading the file does not clear it, and the fix hint MUST NOT say it does: for a high one, change the lines that name it to what the target has now (bring the target in first), whenever they were written; for the medium one of code, nothing needs to change unless the lines use what changed; when no name is referred to, nothing needs to change. A later read of the target's version, or a merge of the target into the workspace (a sync), that contains the change counts as a view; a line written after that view does not rest on it: a warning of the other work while it was uncommitted counts as a view, and an agent rightly keeps the name main still has then; once that work lands, the line is stale whenever it was written. Message of the high case: `<file>: you read L… <when>; main has since changed L… (<commits>) — your change refers to <name> (<path>:<line>), which main removed or renamed`. Under `landing.reads: "read-set"`, a read of a text file from before a sync is judged the same way, from the version read to the target's: `<file>: you read it before your snapshot was synced (a merge or rebase); main changed it since that version — …: update those lines to what main has now (re-reading the file does not clear this)`, or, when the agent has read main's version since, `<file>: you read an older version before your snapshot was synced (a merge or rebase), and main's current one since — …`.
Example: Alice adds a link `[Cache expiry](../cache.md#cache-expiry)`; Bob lands the heading renamed to `## Expiring entries`. Before Alice merges main, her `land` is rejected: `docs/cache.md: … — your change refers to `#cache-expiry` (docs/guides/cache-1.md:11), which main removed or renamed`. She merges main and fixes the link: it lands. If she merges main but leaves the link, it is still rejected.

### `write_skew` (write skew)

Two changes that git merges without a conflict, but whose result is broken. Always **high**, precision `symbol` (`names` for a text file, below).

- `direction: "incoming"`: the transaction's new code uses a function, class or constant whose signature (or what a function returns) the target, or with `--live` another open transaction, changed. A changed return counts only when its shape changed and the call uses the value as it is (`symbols: ["price (returns)"]`). `lines` are the transaction's lines that use it.
  Example: in the `stale_read` case, Alice's `check` also reports `write_skew` incoming on `pkg/report.py`, `symbols: ["area (signature)"]`.
- `direction: "outgoing"`: the transaction changes a function's parameters, name or return, and the target has calls of it in the old form that the transaction did not update. A file the transaction moved (deleted, and added elsewhere with at least half of its lines, the same extension: git's rename detection) is followed: what the target has at its old place is judged in the moved file (merged with it), so the moved file's calls of its own definitions are no break, while an importer elsewhere that still names the old module is. The same move is no `ww` for a target change to the old file that git's merge carries to the new path: the transaction's change of it is its old text to its new one. The check is bounded: the names of all changed definitions are searched for at once (one `git grep`), a definition whose name nothing outside the files the transaction deletes spells costs nothing more, and after a time budget (60 s; `MASCC_BREAKS_BUDGET_MS`) it stops: then one **low** `write_skew` outgoing finding, precision `unchecked`, says `not checked: too large: the calls on <target> of what your change removes or changes were not all checked (<n> of <m> changed definitions not looked at, after <s> s). …`; it warns, never blocks. `callers` lists them; `defPath` is the defining file; `other.commits` is `[target tip]`; `lines: null`.
  Example: Bob changes `area(w, h)` to `area(w, h, unit)` and does not touch `pkg/report.py`. Bob's `check` and `land` report `write_skew` outgoing on `pkg/geo.py`, `callers: [{"path": "pkg/report.py", "line": 6, …}]`.

- **On text files** (a file without a parser), outgoing: the transaction removes or renames a name the file defines (a Markdown heading's anchor, a key of a settings file; [policy.md](policy.md) "The names rule"), and lines that the target added since the transaction's first base still refer to it in the merged result, and to no definition the file still has. A key of a settings file (a setting, a dependency) is referred to only by what reads it: code (an import, `config.get("…")`), a settings file that names it, or prose that names it as a setting's path (`cache.ttl_seconds`); a bare word of Markdown or plain text that is also its key (`e2b`, for `dependencies.e2b`) never is. Precision `names`, `path` and `defPath` the defining file, `symbols: [<name>]`, `callers` the lines, `other.commits` `[target tip]`. Message: `<file>: main has N references to <name> that your change breaks (you removed or renamed it): <path>:<line>, … Update those references in your work, or keep <name>`. The landing's reason says what it breaks by the kind of the defining file: `your change breaks links and references on <target>` (Markdown, plain text), `… uses of those settings …` (JSON, YAML, TOML), `… calls …` (code), `… calls and references …` (a mix). For a definition in code without a parser (`fn x`, `class X`, …) it is **medium** (it warns): names found by shape do not block code. For a heading or a key, same level as for code (it blocks under the default rules): on the recorded text sweeps (bench/results/sig-*, 2026-11-26) every landing it flags broke main, and it flags no landing that passed.
  Example: Alice lands a page with `[Cache expiry](../cache.md#cache-expiry)`; Bob, from a base before it, renames `## Cache expiry` and updates the links he knew of. Bob's `land` reports `write_skew` outgoing on `docs/cache.md`, `callers: [{"path": "docs/guides/cache-1.md", "line": 11, …}]`.

`rules.write_skew: [level, {"direction": "incoming" | "outgoing" | "both"}]` chooses which directions are checked (default `both`). Under `landing.reads: "read-set"` the landing check drops incoming findings about signatures (`read_version_mismatch` covers them) but keeps incoming findings about returns and all outgoing ones.

### `phantom` (phantom)

A search the transaction ran (Grep, Glob, `rg`, `find`, …) would now match a different set of files on the target (or, live, in another workspace), not counting files the transaction wrote itself. `path` is the first file added or removed; precision `file`. **medium** if the transaction has writes, else **low**.
Example: Alice runs Grep `area`; Bob creates `pkg/area2.py`. Alice's `check --live` reports `phantom` on `pkg/area2.py`.

### `dirty_read` (dirty read)

The transaction's code uses another transaction's version of a symbol that has not landed: the agent read that version (the SDK's `read`, or a Read of the file inside the other transaction's workspace) or a warning showed it, and wrote code that only that version accepts (the new name of a rename, a call only the new parameters accept, a value taken apart that the target's version returns as a number). **high**, precision `symbol`, `other.txnId` = the other transaction. **medium**, precision `file`: the agent was told about a change to the file, and that change was then aborted. A blocking `dirty_read` makes the landing wait (result `deferred`) for the other transaction when `rules.dirty_read` has `contention: "stall"` (default), and reject at once with `"reject"`.
Looking is not depending: a look with `mascc diff --uncommitted` is no read of the other version. It makes no dependency, does not order the landings, and its agent is not warned when the other transaction is dropped ([cli.md](cli.md#mascc-diff---uncommitted)); code written after a look is judged as any code is (against the target, and live against other works).
Example: Bob changes `area` to `area(w, h, unit)` and does not commit; Alice reads `../wt-bob/pkg/geo.py` and writes `geo.area(w, h, 2)`. Alice's `check` reports `dirty_read` high, `symbols: ["area (read)"]`, `other.txnId` = Bob's. Had she only run `mascc diff --uncommitted pkg/geo.py:area`, there would be no `dirty_read`.

### `read_version_mismatch` (read version)

The landing's validation produces it (`mascc land`, `mascc check`, `mascc prepare`, and the SDK's `commit()`, `validate()`, `prepare()`), only with `landing.reads: "read-set"` (the default). `check` and `prepare` judge the workspace as if it were committed now, and the interface-write case on a merge of it into the target built without a workspace. A changed line uses an interface (a signature) in a version the target does not have: the version the agent read, was shown, or got from a merge. Or (the "interface-write" case) the transaction changes an interface that a concurrent change on the target now uses in the old form. A line that fits the target's version passes, whatever version the agent saw. Always **high**, precision `symbol`, `lines: null`, `defPath` set; `other` is `{txnId}` of the unlanded source, else `{commits: [target tip]}`.
Example: the `stale_read` case, landed with the default policy: Alice's `land` is rejected with `read_version_mismatch` on `pkg/report.py`; the message quotes the line `return geo.area(w, h) * 2` and both signatures.

### `isolation_violation` (isolation violation)

- `violation: "cross_workspace"`: the transaction read or wrote files in another workspace (another agent's uncommitted copy). One finding per (file, workspace). **high** if it wrote there, else **medium**. `other.workspace` is that workspace (its locator). A file git ignores in that workspace (`git check-ignore` there: build output such as `target/`, `node_modules/`, `dist/`; a tracked file is never ignored, also under an ignored directory) is nobody's uncommitted work: reading it, or searching a directory git ignores there, is no finding, and writing it is **low** (a warning, never blocking).
- `violation: "shared_workspace"`: two top-level agent sessions worked at the same time in this transaction's workspace, so each sees the other's uncommitted writes. **medium**, `path: null`, precision `unknown`, `other.sessionId` = the other session.

Example: Alice runs Read on `<workspace b>/pkg/geo.py`: `isolation_violation` `cross_workspace` medium, `path: "pkg/geo.py"`. With the default `min_severity: "high"`, only a cross-workspace write blocks.

As a warning (`check --warn`, and the findings a landing check queues), the `cross_workspace` findings are **one per (session, other workspace)** while the session's transaction is open, not one per file: the first access queues it; while it is undelivered, a later access to another file of that workspace updates it (its files, their count, the last time, the highest severity, every call, and its text) instead of adding a row. Once it was delivered (the tiers decide; by default these are recorded, never delivered), what it did not tell (another file, or a higher severity: a write to a file it told a read of) goes to a new row, the next for that session and workspace, which grows in turn; a re-read of a file it told adds nothing. A new one also for a new transaction of the session, or a new transaction in the other workspace (its open work is part of the warning's key; accesses made before that work began are not in it). With one file it reads "Isolation broken: you accessed <file> in workspace <ws>, another agent's uncommitted work, …"; with more, "Isolation broken: you read <n> files in workspace <ws> (another agent's uncommitted work): <the first three> (+k more), …" (`read`, `searched`, `wrote`, `read and wrote`; `accessed` with a command). Its `detail_json` is the finding for the whole workspace (`path` only with one file, `callIds` every call) plus `workspaceAccess`: `files` (each `{path, severity, verbs, callIds}`), `fileCount`, `lastAt`, `otherTxnId`. `mascc check` itself still reports one finding per (file, workspace), and the landing check judges those. *Test:* conformance `notify.rs` `reads_of_another_workspace_are_one_warning_per_session_and_workspace`.

### `opaque` (coverage)

The transaction ran shell commands whose reads mascc could not determine (not parsed, or with interpreters, `$(…)`, loops). At most one per transaction: **info**, `path: null`, `other: null`, `callIds: []`; the message says how many calls. It never blocks a landing, at any level, and is never sent as a warning.
Example: Alice runs `python -c "import pkg"` → `opaque` info.

### `duplicate` (duplicate work)

Two works open at the same time, in different workspaces, wrote the same new thing, so that one of them could use the other's. It is judged live, after each write the hook records (the write's added text: what the store recorded, else the tool's input, else the written lines as the file has them), between the writing work and every other open work, never by `check` or `land`, and it never blocks. Each pair of works gets at most one finding per detector, told to both sides (every top-level session of each), whatever the number of names or lines; while it waits undelivered it is updated with what the pair duplicates since. Two detectors, from a measurement on stores recorded in real use, mascc's own among them (8 real duplicates in 164 pairs of concurrent works, 7 of them shipped twice):

- **The same new name** (`detail.duplicate: "names"`): both works define a function, method, type, constant or key (Rust, TypeScript/JavaScript, Python, Go, TOML/JSON/YAML keys, proto messages and rpcs) of the same name, at least 3 characters long, in files of the same language, with the same signature head (the definition's line to `{`, `=` or the end of its signature, whitespace collapsed; a function and a method count as one kind). Not when the name is defined anywhere in the repository at either work's base (`git grep` at the base commit: a template both copied from the target), when the definition is a test (a file under `tests/`, `test/`, `__tests__/`, named `test_*`, `*_test.*`, `*.test.*`, `*.spec.*`, `conftest.py`; a function under `#[test]` or named `test_*`), when it is in a package manifest (`Cargo.toml`, `package.json`, `pyproject.toml`, `go.mod` …), when the name is a common one (`new`, `fmt`, `main`, `default`, `id` …) or when 4 open works or more define it. **high** when one of the names is in the same file in both works; **medium** otherwise.
- **New shared lines** (`detail.duplicate: "lines"`): at least 10 distinct lines (whitespace collapsed, at least 10 characters) that both works added, that neither base has anywhere in the repository, and that fewer than 4 open works added. **medium**.

What the detectors leave out are the false positives of that measurement: methods of the same name in the layers of one API (a core method and its gRPC handler, a client and its server) have different signatures; SDKs of one spec in other languages are other languages; a template copied from the target is in a base; struct-literal lines both wrote (`deleted: false,`) are fewer than 10. Similar but not equal code (Jaccard of shingles, identifier-normalised similarity) is not reported: on that data it found duplicates no better than chance.

The text says who, what, where and what to do: `<path>: <who> also defines `grant_id` with the same signature in their uncommitted work, in the same file; neither of you started with it. One of you can use the other's: agree with them who keeps it.` or `<path>: <who> added the same 12 new lines as you in their uncommitted work, in <their file> (such as `<a line>`); …`. Its detail: `duplicate` (`names` or `lines`), `same_file`, `names` and `sigs` (names), `lines` (how many), `paths` (the recipient's files), `their_paths`, `source_workspace`.

**Identical edits in the same place** are no `duplicate`: when a work's write adds the same lines (at least 2 of 10 characters or more, whitespace collapsed) as another open work's write of the same file, at old lines within 40 of each other, the pair's live `ww` says so at the end of its first line: `Your new lines are identical to their lines L6-13; one of you can drop them.` (to the writer) and `Their new lines are identical to your lines L6-13; one of you can drop them.` (to the other). git would merge the two silently; one of them wrote it for nothing.

Example (docs/examples/two-agents-coordinate.md): `board-core-align` and `board-serve` both add `pub fn grant_id(g: &Grant) -> String` with the same body to `crates/board/core/src/access.rs`. Each gets a `duplicate` high naming `grant_id` and the other's workspace, and their `ww` says the lines are identical.

## Levels and blocking

A rule's level comes from the `isolation` preset or a `rules` entry (`spec/policy.md`). For one finding:

1. The rule is at `"off"` (or, for `write_skew`, the finding's direction is not checked): the finding is not reported.
2. The rule is at `"error"`, and the finding's severity is below the rule's `min_severity` (default `"high"`) or is `info`: level `"warn"`.
3. Otherwise: the rule's level.

A finding **blocks** (stops `mascc land`, makes `mascc check` and `mascc prepare` exit 1) when all of these hold: `landing.validate` is true, its level is `"error"`, and its kind is not `opaque`. `check --json` prints the number of blocking findings as `blocking`. `land --json` lists only the blocking findings, in `results[].blocking`, and counts the others in `belowThreshold`.

Findings in a report are ordered by severity, high first; the order within one severity is not part of the contract.

## Warnings (hook output)

The hook delivers findings of the kinds `ww`, `stale_read`, `write_skew`, `dirty_read`, `read_version_mismatch`, `phantom`, `isolation_violation` (never `opaque`) to agents as text, plus the notification-only kinds (`duplicate` among them). The text and its limits are in `spec/hooks.md`. The finding's kind ends the warning's first line (`[stale_read]`).

A live warning (about other uncommitted work) is judged as `warn.relevance` says ([policy.md](policy.md) "Relevance"): its detail's `precision` is `lines`, `symbol`, or `names` (any text file: lines near the agent's reads and writes, and the names of the change that lines it wrote refer to; never an ordinary word of a sentence).

**What a warning may claim**. The agent judges; mascc routes the change and attaches what a diff cannot show. A warning says only what mascc knows: when the change overlaps lines the agent read or wrote, or (by a parser) code its own code calls, the envelope says so, claiming only what is true for the agent: once the change landed (visible to it), what you built is stale, or what you looked at changed; while it has not landed, it is in another workspace and nothing the agent built on or read changed, so the envelope says that the two changes will be combined when both land, or that what it read does not have the change. When mascc matched a name only, the warning says why it may concern the agent ("Your README.md line 5 refers to `#install`") and the envelope says no more than "It may concern you: a name matches, mascc did not check more." Precision is where mascc blocks: a landing is rejected only for overlapping lines, parsed code, a name of a text file the work still uses after the target removed it (or that the target's new lines use after the work removed it), and the project's checks.

**What a warning carries.** Besides its text, every warning about other work has an **envelope**, made when it is delivered, and a warning judged by names has the **hunks** of the change that concern the agent. Both are in the text (spec/hooks.md "Warning delivery") and as fields in the SDKs (`Warning.envelope`, `Warning.hunks`, `Warning.moreHunks`; [grpc.md](grpc.md) `Envelope`, `Hunk`):

| Field | What |
|---|---|
| `who` | `agent`, `user` (only when it is another user than the recipient's), `workspace` (its directory's name), `branch`; in the JSON envelope of `status --warnings --json` and the SDKs' `Warning` (gRPC `EnvelopeWho`), data never in the text: `host` (the host that continues the work) and `work` (its global id `<host>:<id>`, [distributed.md](distributed.md#another-hosts-work-in-a-warning)), when the warning is about a work of the store |
| `why` | `task` (the other work's `MASCC_TASK`), `commitMessage` (the newest commit of its own; for landed work, the newest commit of the work the landing merged) |
| `state` | `uncommitted`, `committed` (open work with commits of its own), `landed`, `dropped` (aborted); `active`: its session was seen in the last 10 minutes |
| `whyYou` | the recipient's reads and written lines it touches: `{ path, lines, how, word }`, `how` one of `read`, `wrote`, `calls` (its code calls a changed function), and, matched by name only, `uses` (a line it wrote refers to a name of the change, `word`), `read-uses` (a line it read and then built on refers to one), `removes` (its own change removes the name the change adds a reference to; `lines` are in its base) |
| `order` | `{ change, read, write, relation }`: the store revisions of the change and of the recipient's last read and write of what it touches; `relation` `after-write`, `before-write`, `after-read`, `before-read`, `none`. The text says "what you built is stale" (write) or "what you looked at changed" (read) only when a touch is `read`, `wrote` or `calls` and the change landed (not landed: "Your change to <place> and theirs will be combined when both land; check they fit together.", or, when the warning's text says both changed the same lines (whoever integrates second will have to resolve a conflict), "Your change to <place> and theirs overlap: they conflict when the second of you lands."; "What you read in <place> does not have their change: they have not landed it."; state unknown: the order only, "It came after your write of <place>."); for a match by name only it says that the change may concern the agent |
| `merged` | the change is in the recipient's workspace (for landed work: its commit is an ancestor of the workspace's HEAD; uncommitted work: false) |
| `blocksLanding` | a landing of the recipient's work now would be rejected for it (a finding of the landing check at level `error`; uncommitted work: false) |
| `todo` | how to see more, or clear it |
| `notOn` | news of another branch (kind `branch`): the target the work is not on yet; the text says `committed on <branch>, not on <target>`. For such news, `order` compares the other branch's commit with the recipient's read and write by the commit's time, and within the commit's second (git keeps it to the second) by when this machine first had the change |

A warning about the agent's own work (a sync, a checkpoint, a landing's result) has no envelope.

## Diagnostic text

`mascc check` (text format) and `mascc land` (text) print each finding in one shape, as compilers do:

```
<path>:<line>:<col>  <severity>  [live: ]<message>  [<kind>]
    fix: <hint>
```

- `<path>`: `path`, or `.` when it is null.
- `<line>`: `lines[0]`, else the first `callers[].line`, else `1` (never below 1). `<col>` is always `1`.
- `live: ` is printed when `live` is true.
- `<message>`: `message` without a leading `"<path>: "`.
- The `fix:` line is indented four spaces more than the first line (the first line may itself be indented). Every rule kind has a hint; its wording is not part of the contract. In a hint, `<target>` is replaced by the target branch name.
- Fields are separated by two spaces. Colour is used only when stdout is a terminal and `NO_COLOR` is unset; then the kind and the hint are dim and the severity is coloured.

## SARIF

`mascc check --format sarif` prints a SARIF 2.1.0 log (`$schema` `https://json.schemastore.org/sarif-2.1.0.json`, `version: "2.1.0"`) with one run:

- `runs[0].tool.driver`: `name: "mascc"`, `version` = mascc's version, `informationUri` = the docs URL, `rules` = one rule per kind present in the results, sorted by id. Each rule: `id` and `name` = the kind, `shortDescription.text`, `helpUri` and `help.text` pointing at the findings docs.
- `runs[0].originalUriBaseIds.SRCROOT.uri` = `file://` + the current workspace root, ending in `/`.
- One result per finding, in report order:

| SARIF | From the finding |
|---|---|
| `ruleId` | `kind` |
| `ruleIndex` | index of `kind` in `tool.driver.rules` |
| `level` | from `severity`: `high` → `error`, `medium` → `warning`, `low` → `note`, `info` → `none` |
| `message.text` | the message without the path prefix; then `\nFix: <hint>` when there is a hint |
| `locations[0].physicalLocation.artifactLocation` | `uri` = URI-encoded `path` (or `.`), `uriBaseId: "SRCROOT"` |
| `locations[0].physicalLocation.region` | `startLine` and `startColumn` as in the diagnostic text; `endLine` = max(startLine, `lines[1]`) when `lines` is set |
| `properties` | `severity`, `txnId`, `blocking` (boolean, as in "Levels and blocking"), `symbols` when present |

SARIF `level` follows the severity, not the rule's level: a high finding of a rule at `"warn"` is a SARIF `error` with `properties.blocking: false`.
