"""A real board service for the live tests: ``mascc board serve --project <name> --test`` with its cwd, HOME and
MASCC_HOME in a private temporary directory (spec/board.md §10.2), so it touches no repository and no real board.

The mascc program is MASCC_BIN, else this checkout's target/release/mascc; ``find_mascc`` says why there is none
usable (no program, or one without ``board serve``)."""

from __future__ import annotations

import os
import shutil
import signal
import subprocess
import tempfile
import time
from pathlib import Path
from typing import Dict, Optional, Tuple

CHECKOUT = Path(__file__).resolve().parents[3]
PROJECT = "sdk-py"


def find_mascc() -> Tuple[Optional[str], str]:
    """``(path, "")`` of a mascc program that has ``board serve``, else ``(None, why)``."""
    b = os.environ.get("MASCC_BIN") or str(CHECKOUT / "target" / "release" / "mascc")
    if not os.path.exists(b):
        return None, f"no mascc at {b} (build it with `cargo build --release -p mascc-cli`, or set MASCC_BIN)"
    try:
        r = subprocess.run([b, "board", "serve", "--help"], capture_output=True, text=True, timeout=30,
                           cwd=tempfile.gettempdir(), stdin=subprocess.DEVNULL)
    except (OSError, subprocess.TimeoutExpired) as e:
        return None, f"{b} does not run: {e}"
    if r.returncode != 0 or "serve --project" not in (r.stdout + r.stderr):
        return None, f"{b} has no `board serve`"
    return os.path.abspath(b), ""


class BoardServer:
    """One ``mascc board serve`` in a directory of its own. ``address`` is its socket (``unix:<path>``); ``stop`` and
    ``start`` restart it on the same store."""

    def __init__(self, bin: str, project: str = PROJECT, *, test_controls: bool = True) -> None:
        self.bin = bin
        self.project = project
        self.test_controls = test_controls
        # A socket's path has a limit of about 100 bytes, and macOS's TMPDIR is long: /tmp when there is one.
        self.base = Path(tempfile.mkdtemp(prefix="mbpy-", dir="/tmp" if os.path.isdir("/tmp") else None)).resolve()
        self.home = self.base / "home"
        self.cwd = self.base / "run"
        self.home.mkdir()
        self.cwd.mkdir()
        self.socket = self.home / "m" / "boards" / project / "board.sock"
        self.proc: Optional["subprocess.Popen[bytes]"] = None
        self.stderr = self.base / "serve.err"
        self.starts = 0
        """How many times it was started: as many listen lines to wait for."""

    @property
    def address(self) -> str:
        return f"unix:{self.socket}"

    def env(self) -> Dict[str, str]:
        env = {k: v for k, v in os.environ.items() if not k.startswith("MASCC_")}
        env.update(HOME=str(self.home), MASCC_HOME=str(self.home / "m"), MASCC_DAEMON="off", NO_COLOR="1")
        return env

    def start(self, timeout: float = 60.0) -> None:
        assert self.proc is None, "already started"
        self.starts += 1
        with open(self.stderr, "ab") as err:
            self.proc = subprocess.Popen([self.bin, "board", "serve", "--project", self.project] + (["--test"] if self.test_controls else []),
                                         cwd=self.cwd, env=self.env(), stdin=subprocess.DEVNULL,
                                         stdout=subprocess.DEVNULL, stderr=err)
        # The server makes its socket after it opened the store and prints one line when it listens.
        deadline = time.monotonic() + timeout
        while not (self.socket.exists() and self._listening()):
            if self.proc.poll() is not None:
                raise RuntimeError(f"mascc board serve exited {self.proc.returncode}: {self.stderr.read_text()}")
            if time.monotonic() > deadline:
                self.stop()
                raise RuntimeError(f"mascc board serve did not start: {self.stderr.read_text()}")
            time.sleep(0.02)

    def _listening(self) -> bool:
        lines = self.stderr.read_text().splitlines() if self.stderr.exists() else []
        starts = sum(1 for line in lines if line.startswith("mascc board serve: project"))
        return starts >= self.starts

    def stop(self) -> None:
        if self.proc is None:
            return
        if self.proc.poll() is None:
            self.proc.send_signal(signal.SIGTERM)
            try:
                code = self.proc.wait(30)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait()
                raise RuntimeError("mascc board serve did not exit on SIGTERM")
            assert code == 0, f"mascc board serve exited {code} on SIGTERM: {self.stderr.read_text()}"
        self.proc = None

    def restart(self) -> None:
        self.stop()
        self.start()

    def close(self) -> None:
        try:
            self.stop()
        finally:
            shutil.rmtree(self.base, ignore_errors=True)
