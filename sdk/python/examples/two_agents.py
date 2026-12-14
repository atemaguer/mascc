"""Two scripted "agents" in two workspaces (of kind ``git-worktree``) of a temporary repository, driven through the
SDK with no hooks (a port of examples/two_agents.rs; it prints the same lines). The refactorer changes the signature
of area(); the reporter has read area() and calls it. The reporter is warned about the change while both are still working, and its landing is
rejected once the change has landed.

Run it (with the mascc program on PATH, or named by MASCC_BIN):

    uv run --project sdk/python python sdk/python/examples/two_agents.py
"""

from __future__ import annotations

import os
import subprocess
import tempfile
from pathlib import Path
from typing import Callable, NamedTuple

import mascc

GEOMETRY = "def area(width, height):\n    return width * height\n"
GEOMETRY_V2 = 'def area(width, height, unit):\n    return f"{width * height} {unit}"\n'
REPORT = "from geometry import area\n\n\ndef summary():\n    return area(2, 3)\n"


class Outcome(NamedTuple):
    warnings: mascc.Warnings
    landed: mascc.LandResult
    rejected: mascc.LandResult


def git(cwd: Path, *args: str) -> None:
    subprocess.run(["git", "-c", "user.name=demo", "-c", "user.email=demo@example.com", *args], cwd=cwd, check=True, capture_output=True)


def write(cwd: Path, file: str, text: str) -> None:
    (cwd / file).write_text(text)


def two_agents(say: Callable[[str], None]) -> Outcome:
    """The demo; ``say`` gets each line it prints."""
    with tempfile.TemporaryDirectory(prefix="mascc-two-agents-") as tmp:
        d = Path(tmp).resolve()
        # Keep this demo's state inside the temporary directory. (The server the SDK starts exits when its socket is
        # removed with the directory, or when this process exits.)
        os.environ.setdefault("MASCC_HOME", str(d / "mascc-home"))
        # A repository with one commit on main, and one workspace (made with `git worktree add`, on its own branch) per
        # agent. `begin` takes the workspace's path.
        repo = d / "repo"
        (repo / "src").mkdir(parents=True)
        git(repo, "init", "-q", "-b", "main")
        write(repo, "src/geometry.py", GEOMETRY)
        git(repo, "add", "-A")
        git(repo, "commit", "-q", "-m", "geometry")
        refactorer_dir = d / "refactorer"
        reporter_dir = d / "reporter"
        git(repo, "worktree", "add", "-q", "-b", "refactorer", str(refactorer_dir))
        git(repo, "worktree", "add", "-q", "-b", "reporter", str(reporter_dir))

        with mascc.open(repo) as m:
            refactorer = m.begin(refactorer_dir, agent="refactorer", task="add-units")
            reporter = m.begin(reporter_dir, agent="reporter", task="summary")

            # The reporter reads area() and writes code that calls it.
            reporter.observe(mascc.ReadObservation("src/geometry.py", content=GEOMETRY))
            write(reporter_dir, "src/report.py", REPORT)
            reporter.observe(mascc.WriteObservation("src/report.py", created=True, after=REPORT))
            git(reporter_dir, "add", "-A")
            git(reporter_dir, "commit", "-q", "-m", "summary")

            # The refactorer changes area()'s signature.
            write(refactorer_dir, "src/geometry.py", GEOMETRY_V2)
            refactorer.observe(mascc.WriteObservation("src/geometry.py", before=GEOMETRY, after=GEOMETRY_V2))
            git(refactorer_dir, "commit", "-q", "-am", "area: add a unit")

            # Before the reporter's next step, the harness asks what invalidates its reads, and shows the warnings.
            warnings = reporter.invalidations()
            for w in warnings:
                say(
                    f"warning for reporter: {w.severity} {w.kind} {w.path or 'null'} {w.symbol or ''} "
                    f"({w.facet or ''}) from {w.from_.agent or 'null'}"
                )
            say(m.format(warnings))

            # The refactorer commits first. The reporter's transaction now calls area() with the old signature: its
            # commit is rejected.
            landed = refactorer.commit()
            say(f"refactorer: {landed.result}")
            rejected = reporter.commit()
            say(f"reporter: {rejected.result}: {rejected.reason or 'null'}")
            for f in rejected.blocking:
                say(f"  {f.severity} {f.kind} {f.path or 'null'}: {f.message}")
        return Outcome(warnings, landed, rejected)


if __name__ == "__main__":
    two_agents(print)
