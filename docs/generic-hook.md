# Hook events from any harness

`mascc hook` reads Claude Code's and Codex's hook payloads. A program that runs agents under other harnesses (Cursor,
OpenCode, its own) usually sees their tool calls in a form of its own already: "read these files", "ran this shell
command". It can pass those to mascc as they are, in one small JSON object per event, with
`mascc hook --agent generic` (or `MASCC_HARNESS=generic`), instead of forging a Claude Code payload per harness.
mascc records each event as the Claude Code event it means, so everything stig does for a Claude Code agent (what
it records, the warnings, write leases, the automatic sync, landing at the end of a session) it does for this one.
Reference: [spec/hooks.md](../spec/hooks.md) §12, the schemas
[hook-generic-input.json](../spec/schemas/hook-generic-input.json) and
[hook-generic-answer.json](../spec/schemas/hook-generic-answer.json).

## The events

Send one event per call on stdin, in the agent's directory (or with `cwd`), with the same environment as any hook
(`MASCC_AGENT`, `MASCC_TASK`, and for a checkout you manage `MASCC_REPO` and `MASCC_WORKSPACE`:
[host-managed-checkouts.md](host-managed-checkouts.md)):

```sh
echo '{"event":"start","session":"s-17"}' | mascc hook --agent generic
echo '{"event":"pre","session":"s-17","call":"c-4","tool":"read","name":"view","paths":["src/app.py"],"lines":[[10,40]]}' | mascc hook --agent generic
echo '{"event":"post","session":"s-17","call":"c-4","tool":"read","name":"view","paths":["src/app.py"],"lines":[[10,40]]}' | mascc hook --agent generic
```

- `event`: `start` (the session started), `prompt` (a user turn starts), `pre` (a tool call is about to run),
  `post` (it ended), `batch` (all the calls of one model response ended), `stop` (the agent's turn ended), `end`
  (the session ended).
- `session`: the same id for every event of one agent session (any text: a `/` in it is no subagent). A new id for
  the next attempt of the same work is fine: what was queued for the work and not delivered goes to the new session
  at its first event. `call`: the same id at a call's `pre` and `post`.
- `harness`: the harness the session runs under, as people know it (`Cursor`, `OpenCode`; up to 40 characters).
  `mascc status` and the note another agent gets in a shared checkout name the session by it (`Builder (Cursor, 2m
  ago)`), instead of `generic`.
- `tool`: what the call does, whatever the harness calls it (`name`, kept with the call):
  - `read` with `paths`, and `lines` per path (`[start, end]`, or null for the whole file), and if you know it,
    `versions` per path (the git blob id of what was read, or null): what "read before it changed" is judged by;
  - `write` with `paths`: mascc compares the files before (at `pre`) and after (at `post`) to see which lines
    changed. A harness that sends no `pre`, or whose `pre` may come after the write, still gets the changed lines:
    mascc compares with what the work had before the call as far as it knows (its last published state);
  - `exec` with `command`, the shell text: mascc reads it as it reads a Claude Code shell call (`cat`, `sed -n`,
    `grep`, redirections, …), and watches a command it can't follow (a `python3 -c` that edits a file): the lines it
    changed are its writes, with or without a `pre`. Codex's `apply_patch` sent as a command is read as the patch;
  - `search` with `pattern`, `paths` (where), `glob`, and at `post` the files it `found`;
  - `other`: anything else (a web fetch, a plan update); recorded as a call of `name`. mascc can't know what a tool
    it has never heard of did, so it checks for writes after the fact, as for an `exec` it can't follow: the files that
    changed against what the work had before the call are its writes, with their changed lines. An edit tool you did
    not map (OpenCode's `apply_patch` sent as `other`) is still seen, and a read-only one costs what an `exec` that
    changed nothing costs. Still map each edit tool to `write` with its `paths`: then the file at `pre` is the exact
    pre-image, where `other` is compared with mascc's last known state (a change it did not hear of since then would
    count as the `other`'s), and a lease on the file can be checked before the call runs.
- At `post`, `ok: false` says the call failed; `output` is what an `exec` printed.
- Fields mascc doesn't know are ignored, so the host may send its own.

Send `batch` after each model response if your harness has that moment (it is when mascc brings finished work into
the workspace), and `stop` at the end of each turn.

## Agents in a sandbox

When the agent works in a sandbox mascc can't read (a VM, a container on another machine), mascc runs on the host
only, and your **host-side adapter** sends the agent's events, with **paths relative to the sandbox's checkout**:

1. Attach the task with no directory, on the host:

   ```sh
   mascc workspace attach --no-dir --repo ~/src/app --task tag-7/work/42 --start 9b21e07 --target main --agent builder --json
   ```

   It prints the workspace id, as for a directory ([host-managed-checkouts.md](host-managed-checkouts.md)). If your
   events carry absolute paths in the sandbox, add `--root /workspace/app` (the checkout's path there); else send
   paths relative to the checkout, and no `cwd` (or one relative to the checkout).
2. After each call that may have written (`write`, `exec`, `other`), read the work's **state** with one command in the
   sandbox, at the checkout, `<base>` being the attach's base (`--json`'s `base`):

   ```sh
   i=$(mktemp) && cp "$(git rev-parse --git-path index)" "$i" && GIT_INDEX_FILE="$i" git add -A -N &&
     GIT_INDEX_FILE="$i" git -c core.quotePath=false diff --no-renames --full-index -U0 --no-color <base>; rm -f "$i"
   ```

   (a throwaway index, so new files count and the agent's own index is untouched). Send it with the call's `post` as
   `state`: one object per file of the diff, `{"path", "base", "blob", "hunks"}`: `path` from `diff --git a/<path>`,
   `base` and `blob` from its `index <base>..<blob>` line (all zeros: `null`), and one `[a, b, c, d]` per
   `@@ -a,b +c,d @@` line (a count left out is 1; a binary file: `"hunks": null`):

   ```json
   {"event": "post", "session": "s-17", "call": "c-9", "tool": "write", "name": "edit", "paths": ["src/app.py"],
    "state": [{"path": "src/app.py", "base": "9c2e…", "blob": "41d7…", "hunks": [[12, 1, 12, 3]]}]}
   ```

   The state is the whole work against its base (every changed file), not the call's change: mascc works out what the
   call changed from the state before. A report that is lost is made up by the next.
3. Everything else is as above: the hook runs on the host with `MASCC_REPO` and `MASCC_WORKSPACE`, and its answer goes
   to the agent through your adapter.

What mascc knows of such a work is its files' changed lines and blob ids, never their text: warnings between it and
other works, its reads going stale, and `prepare --task` are judged by lines as for any work; other agents are told
its lines but shown none of its code (`mascc diff` says `its text is in their host's sandbox`), and a definition in
its files is judged by lines, not by symbol. Its events go into this host's log like any other, so another host that
applies the log knows the same (spec/distributed.md §11). Reference: [spec/hooks.md](../spec/hooks.md) §12 "A work
with no directory".

## The answer

Always one JSON object:

```json
{"warnings": [{"id": "w-3f1c0a9e5b2d7c41", "severity": "conflict", "kind": "ww", "label": "changed the same code",
  "path": "src/billing.rs", "lines": [40, 58], "other": {"agent": "reviewer", "…": "…"}, "text": "…"}],
 "context": "[mascc] 1 warning about parallel work in this repository:\n- [high] src/billing.rs: …",
 "decision": "allow"}
```

- `context` is the text a Claude Code agent would get: give it to the agent (with the tool's result, or before the
  call for `pre`) if your harness takes extra context.
- `warnings` are the same warnings as data, the objects of `MASCC_ANSWER=full`: a stable `id`, a `severity`
  (`conflict` or `awareness`) to branch on, where, and who the other work is. Show them to people as you like.
- `decision`, at `pre` only: `deny` or `ask` (with `reason`) when another work holds a lease on a file the call would
  write; else `allow`. Your host enforces it: don't run a denied call, and ask a person for an `ask`.

A malformed event (not JSON, an unknown `event` or `tool`, a missing `session`, a `read` without `paths`, …) is a bug
in the host: mascc exits 2, prints one line on stderr (`mascc hook: bad generic event: …`) and records nothing. With
a harness's own payloads mascc never fails; here it does, so you find the bug.
