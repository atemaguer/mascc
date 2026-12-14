"""The hook's time with and without traced access (run inside the container by container-test.sh --overhead).

In two scratch repositories with mascc enabled, an agent runs the same opaque shell command (a Python heredoc that reads
three modules) N times, the two interleaved: PreToolUse, the command, PostToolUse. In one the command runs plainly; in
the other it runs under `mascc trace exec` and the hook reads its trace (MASCC_TRACE_DIR). Prints the median times of the command
and of the PostToolUse hook, and what the traced calls recorded.
"""

import json
import os
import shutil
import sqlite3
import statistics
import subprocess
import tempfile
import time

N = 40
MASCC = os.environ["MASCC_BIN"]
COMMAND = "python3 - <<'EOF'\nimport sys\nsys.path.insert(0, 'pkg')\nimport a, b, c\nprint(a.X + b.X + c.X)\nEOF"


def main() -> None:
    base = tempfile.mkdtemp(prefix="mascc-hook-overhead-")
    try:
        repos = {traced: setup(base, traced) for traced in (False, True)}
        times = {False: ([], []), True: ([], [])}
        for i in range(N):  # interleaved, so that the machine's load falls on both alike
            for traced in (False, True):
                cmd_ms, post_ms = call(*repos[traced], traced, i)
                times[traced][0].append(cmd_ms)
                times[traced][1].append(post_ms)
        for traced in (False, True):
            report(traced, *times[traced], recorded(*repos[traced]))
    finally:
        shutil.rmtree(base, ignore_errors=True)


def setup(base: str, traced: bool) -> tuple:
    repo = os.path.join(base, "traced" if traced else "plain")
    os.makedirs(os.path.join(repo, "pkg"))
    for name in "abc":
        with open(os.path.join(repo, "pkg", f"{name}.py"), "w") as f:
            f.write("X = 1\n" + "".join(f"def f{i}():\n    return {i}\n\n" for i in range(50)))
    env = dict(os.environ, HOME=base, MASCC_HOME=os.path.join(base, "home-" + os.path.basename(repo)), MASCC_DAEMON="off", MASCC_SERVE="off",
               GIT_AUTHOR_NAME="t", GIT_AUTHOR_EMAIL="t@t", GIT_COMMITTER_NAME="t", GIT_COMMITTER_EMAIL="t@t")
    if traced:
        env["MASCC_TRACE_DIR"] = os.path.join(base, "traces")
    git = lambda *a: subprocess.run(["git", *a], cwd=repo, env=env, check=True, capture_output=True)
    git("init", "-q", "-b", "main")
    git("add", "-A")
    git("commit", "-qm", "init")
    subprocess.run([MASCC, "setup", "--no-hooks"], cwd=repo, env=env, check=True, capture_output=True)
    git("switch", "-q", "-c", "work")
    return repo, env


def call(repo: str, env: dict, traced: bool, i: int) -> tuple:
    payload = {"session_id": "s1", "cwd": repo, "tool_name": "Bash", "tool_use_id": f"toolu_{i}", "tool_input": {"command": COMMAND}}
    hook(env, repo, {**payload, "hook_event_name": "PreToolUse"})
    t = time.monotonic()
    argv = [MASCC, "trace", "exec", "--", COMMAND] if traced else ["bash", "-c", COMMAND]
    out = subprocess.run(argv, cwd=repo, env=env, check=True, capture_output=True, text=True).stdout
    cmd_ms = (time.monotonic() - t) * 1000
    response = {"stdout": out, "stderr": "", "interrupted": False}
    return cmd_ms, hook(env, repo, {**payload, "hook_event_name": "PostToolUse", "tool_response": response})


def recorded(repo: str, env: dict) -> list:
    db = subprocess.run([MASCC, "store", "path"], cwd=repo, env=env, check=True, capture_output=True, text=True).stdout.strip()
    return sqlite3.connect(db).execute(
        "SELECT a.mode, r.path FROM access a JOIN call c ON c.id = a.call_id LEFT JOIN resource r ON r.id = a.resource_id WHERE c.tool_use_id = 'toolu_0' AND a.mode != 'exec' ORDER BY r.path"
    ).fetchall()


def hook(env: dict, cwd: str, payload: dict) -> float:
    t = time.monotonic()
    subprocess.run([MASCC, "hook", "--agent", "claude-code"], cwd=cwd, env=env, input=json.dumps(payload), text=True, check=True, capture_output=True)
    return (time.monotonic() - t) * 1000


def report(traced: bool, cmd_ms: list, post_ms: list, rows: list) -> None:
    how = "traced" if traced else "plain "
    q = lambda v: f"median {statistics.median(v):.1f} ms, p90 {sorted(v)[int(len(v) * 0.9)]:.1f} ms"
    print(f"{how}: command {q(cmd_ms)}; PostToolUse hook {q(post_ms)} (n={N}); recorded: {rows}")


if __name__ == "__main__":
    main()
