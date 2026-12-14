from __future__ import annotations

import time
from typing import Callable

import mascc
from conftest import Sandbox, git

GEOMETRY = "def area(width, height):\n    return width * height\n"
GEOMETRY_V2 = 'def area(width, height, unit):\n    return f"{width * height} {unit}"\n'
REPORT = "from geometry import area\n\n\ndef summary():\n    return area(2, 3)\n"

# The warning most tests make is a stale read: b read src/app.py, a changed foo's signature. b only read it, so its tier
# is `digest` (spec/policy.md "Signals", spec/hooks.md "Warning delivery"): not pushed, not in a plain
# `invalidations()`, but at b's next natural break (`invalidations(digest=True)`). A test of the push makes stale reads
# interrupt with this policy (`signals.delivery` decides every warning of its kind, whatever its tier).
STALE_READS_INTERRUPT = {"signals": {"delivery": {"stale_read": "interrupt"}}}


def wait_for(cond: Callable[[], bool], timeout: float = 10.0, what: str = "a condition") -> None:
    deadline = time.monotonic() + timeout
    while not cond():
        assert time.monotonic() < deadline, f"timed out waiting for {what}"
        time.sleep(0.02)


def edit_foo(sb: Sandbox, new: str = "def foo(a, b):") -> mascc.WriteObservation:
    """Change foo in wt-a, on disk, and the observation of it."""
    before = sb.read(sb.wt("a"), "src/app.py")
    after = before.replace("def foo(a):", new)
    sb.write(sb.wt("a"), "src/app.py", after)
    return mascc.WriteObservation("src/app.py", before=before, after=after)


def read_app(sb: Sandbox, wt: str = "b") -> mascc.ReadObservation:
    return mascc.ReadObservation("src/app.py", content=sb.read(sb.wt(wt), "src/app.py"))


def commit_all(cwd: object, msg: str) -> None:
    git(cwd, "add", "-A")  # type: ignore[arg-type]
    git(cwd, "commit", "-q", "-m", msg)  # type: ignore[arg-type]
