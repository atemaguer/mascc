# File-access tracing

mascc (Multi-agent System Concurrency and Coordination) is a suite of concurrency and coordination tools for multi-agent systems, two independent tools, each usable alone: **stig**, coordination through the shared work, and **the board**, coordination through communication. This page is about one capability of stig: tracing what a shell command read.

stig learns what an agent read and wrote from its tool calls. For the file tools (Read, Edit, Write, Grep, Glob, apply_patch) this is exact. For shell commands mascc reads the command: `cat`, `sed -n`, `grep` and redirections are understood. Other commands are **opaque**: a Python script on stdin, a loop, a test run. After an opaque command mascc still finds what it changed (by comparing the files before and after), but it does not know what it **read**. So if another agent then changes a file that the script read, mascc can't warn, and the landing check can't reject the work as a stale read.

**Tracing** closes this gap. Where the agent's machine can trace processes, every shell command runs under a tracer, and mascc records every file that any process of the command read or wrote. A script's reads then count like any other read: in warnings, in stale reads, and in the resting rule.

Tracing is a capability of the **workspace kind** (the reference is [spec/hooks.md](../spec/hooks.md) §11). The operator of a sandbox controls its machine, so the cost and the permissions are theirs to accept. A local git worktree stays as light as before: no kind traces by default.

## What it needs

- **Linux, and strace 5.3 or later** (Debian and Ubuntu: `apt-get install strace`). There is no tracer on macOS.
- **No extra capability in an ordinary container.** strace traces only the processes it starts itself. Docker's default seccomp profile allows this from Docker 19.03 on Linux 4.8 and later, also for a user with no capabilities at all. The tests run so: `--network none`, an unprivileged user, `CapEff` 0.
- Where `ptrace` is refused (an older Docker, some hardened profiles, gVisor's default platform), give the container `--cap-add SYS_PTRACE`. Without it, commands still run, untraced, and each trace header says why.
- Why strace, and not fanotify or eBPF: fanotify needs `CAP_SYS_ADMIN`, and eBPF needs `CAP_BPF` and `CAP_PERFMON` (or `CAP_SYS_ADMIN`) and kernel features that the operator of a hosted container often can't choose. strace needs nothing more than the container already has, and it tags every event with the process, so a trace is exactly one command's process tree.

## Turning it on

1. Run every shell command of the agent through `mascc trace exec --`. For Claude Code, set this in the sandbox's environment:

   ```sh
   export CLAUDE_CODE_SHELL_PREFIX="mascc trace exec --"
   ```

   A harness that can give each command the tool call's id should also set `MASCC_CALL=<tool_use_id>` for it: then a trace is matched by id, not by its command text.
2. Tell mascc where the traces go: the workspace's kind does this (the `sandbox` kind will). Until then, set `MASCC_TRACE_DIR` to a directory of the sandbox, for the agent and its hooks alike:

   ```sh
   export MASCC_TRACE_DIR=/var/tmp/mascc-traces
   ```

Check it: `mascc trace exec -- cat README.md` prints the file and leaves a trace in the directory; `mascc trace parse <file>.strace` lists what it names. The hook removes each trace when it takes it.

## What it records

At a shell call's PostToolUse, the hook takes the call's trace and records:

- **Reads** of the workspace's files, with the lines of the bytes the processes read (a read whose position is unknown, a file mapped into memory, a script run: the whole file). The version read is the file as the command saw it.
- **Writes** of files whose content changed, with the changed lines when mascc knows the file's text before the command (it did not differ from HEAD), else as a write of unknown lines.

It leaves out:

- files outside the workspace: the interpreter, the libraries, `/tmp`, caches elsewhere;
- `.git`, files git ignores (they never land), and anything a `git` process did (`git status` reads every file; that is not the agent reading them);
- the files `workspaces.trace_ignore` names: by default `__pycache__`, `*.pyc`, the caches of pytest, mypy and ruff, `.tox`, `.venv`, `venv`, `node_modules`, `.cache`, and `target/` ([configuration.md](configuration.md)).

What the hook already understood from the command wins: for `sed -n 5p notes.txt` it records line 5, although sed read the whole file. A traced call is no longer opaque, so it does not count in the `opaque` finding.

**What it does not see:** what a command does after its PostToolUse (a command started in the background is seen only until then); files touched by MCP tools or other processes that do not run through the shell; and reads the agent does from memory of earlier calls (as without tracing).

## What it costs

Measured in a Linux container (Apple Silicon, OrbStack, `scripts/trace/container-test.sh --overhead`):

| What | Untraced | Traced |
|---|---|---|
| The Python SDK's tests (43 tests that start `mascc serve`, git and many subprocesses; 3 runs each) | 14.0, 14.3, 28.0 s | 33.3, 47.4, 52.6 s |
| One small command (a Python heredoc importing three modules; median of 40) | 7.4 ms | 13.5 ms |
| The PostToolUse hook of that command (median of 40, interleaved) | 53.5 ms | 55.9 ms |

So a heavy test run takes about 2.5 to 3.3 times as long, and a small command about 6 ms more (strace starting). The hook's difference is within the noise of the machine (it was busy: the same hook took 12 to 14 ms on a quiet run). The SDK run's trace was 54 MB (475,000 lines, 10,000 file accesses, 37 of them in the checkout), and mascc parsed it in 0.35 s.

How the cost was brought down (one run of the same SDK tests each, untraced 15 to 17.5 s): strace stopping the processes at every system call: 124 to 151 s; with `--seccomp-bpf` (it stops them only at the traced calls): 45 s; without tracing the write calls too (a file opened for writing is checked by its content instead): 39 s, which is what mascc uses; tracing only the opens would cost 32 s but lose the lines read.

The cost is in the traced processes, and grows with how many file and read calls they make: a test suite that starts servers and many subprocesses is close to the worst case. The hook itself costs about the same with a trace as without: reading and filtering a trace of a few hundred lines is fast, and a trace of half a million lines parses in under half a second.

## Testing it

The default test run needs no Linux: it uses traces recorded once. The tests that run strace for real are marked `#[ignore]` and run in a container:

```sh
scripts/trace/container-test.sh              # build mascc for Linux, run the tests that need strace
scripts/trace/container-test.sh --overhead   # also measure the cost
```
