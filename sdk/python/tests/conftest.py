"""Sandboxes for the tests, as the conformance harness builds them (crates/conformance/src/lib.rs): a temporary
repository with two workspaces wt-a and wt-b (made with `git worktree add`), its own HOME and MASCC_HOME, GIT_CEILING_DIRECTORIES at the sandbox,
and `mascc setup --no-hooks`. The mascc program is MASCC_BIN (default: this checkout's target/release/mascc).

Every mascc process (the ones the tests run and the servers the SDK starts) runs with its cwd in a sandbox: nothing
here touches a real repository."""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import tempfile
import time
from pathlib import Path
from typing import Dict, Iterator, List, Optional

import grpc
import pytest

from mascc._discovery import EXIT_ANOTHER_SERVER, Address

CHECKOUT = Path(__file__).resolve().parents[3]
DEFAULT_FILES = {
    "src/app.py": "def foo(a):\n    return a\n\n\ndef bar():\n    return foo(1)\n",
    "README.md": "# demo\n",
}
GIT_ENV = {
    "GIT_AUTHOR_NAME": "conformance",
    "GIT_AUTHOR_EMAIL": "conformance@example.com",
    "GIT_COMMITTER_NAME": "conformance",
    "GIT_COMMITTER_EMAIL": "conformance@example.com",
    "GIT_CONFIG_NOSYSTEM": "1",
}


def mascc_bin() -> str:
    b = os.environ.get("MASCC_BIN") or str(CHECKOUT / "target" / "release" / "mascc")
    if not os.path.exists(b):
        pytest.exit(f"no mascc at {b}: run `cargo build --release -p mascc-cli`, or set MASCC_BIN", returncode=2)
    return os.path.abspath(b)


def safe_path() -> str:
    """PATH without directories that hold a `claude` or `codex` program."""
    dirs = os.environ.get("PATH", "").split(":")
    return ":".join(d for d in dirs if d and not any(os.path.exists(os.path.join(d, p)) for p in ("claude", "codex")))


def git(cwd: Path, *args: str) -> str:
    r = subprocess.run(["git", *args], cwd=cwd, capture_output=True, text=True)
    assert r.returncode == 0, f"git {args}: {r.stderr}"
    return r.stdout.strip()


class Sandbox:
    def __init__(self, base: Path, bin: str, files: Optional[Dict[str, str]] = None, setup: bool = True) -> None:
        self.base = base
        self.bin = bin
        self.home = base / "home"
        self.main = base / "main"
        self.home.mkdir()
        self.main.mkdir()
        self.wts: Dict[str, Path] = {}
        git(self.main, "init", "-q", "-b", "main")
        for rel, text in (files or DEFAULT_FILES).items():
            self.write(self.main, rel, text)
        git(self.main, "add", "-A")
        git(self.main, "commit", "-q", "-m", "init")
        for name in ("a", "b"):
            self.add_workspace(name)
        if setup:
            r = self.mascc("setup", "--no-hooks")
            assert r.returncode == 0, r.stderr

    def add_workspace(self, name: str) -> Path:
        d = self.base / f"wt-{name}"
        git(self.main, "worktree", "add", "-q", "-b", name, str(d), "main")
        self.wts[name] = d.resolve()
        return self.wts[name]

    def wt(self, name: str) -> Path:
        return self.wts[name]

    def write(self, root: Path, rel: str, text: str) -> None:
        p = root / rel
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(text)

    def read(self, root: Path, rel: str) -> str:
        return (root / rel).read_text()

    def mascc(self, *args: str, cwd: Optional[Path] = None) -> "subprocess.CompletedProcess[str]":
        return subprocess.run([self.bin, *args], cwd=cwd or self.main, capture_output=True, text=True, timeout=120)

    @property
    def state_dir(self) -> str:
        return self.mascc("store", "path", "--dir").stdout.strip()

    @property
    def socket(self) -> str:
        """The server's socket, where the SDK connects (``mascc store path --json``, ``grpcSocket``)."""
        return str(json.loads(self.mascc("store", "path", "--json").stdout)["grpcSocket"])

    def serve(self, *args: str) -> "subprocess.Popen[bytes]":
        """A server started by the test (another client's, as far as the SDK is concerned), returned once it accepts
        connections. Not once its socket exists: a server killed with SIGKILL leaves its socket behind, and the new
        one replaces it only when it is ready (it opens the store first: slow under load)."""
        sock = self.socket

        def start() -> "subprocess.Popen[bytes]":
            return subprocess.Popen([self.bin, "serve", "--exit-with", str(os.getpid()), *args], cwd=self.main,
                                    stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)

        p = start()
        deadline = time.monotonic() + 30
        while not accepts(sock):
            code = p.poll()
            if code == EXIT_ANOTHER_SERVER and time.monotonic() < deadline:
                # The server killed just before still held the store's lock a moment (a child forked by one of its
                # threads keeps a copy of the lock's descriptor until its exec): start it again, as the SDK does.
                p = start()
                continue
            assert code is None, p.stderr.read().decode() if p.stderr else ""
            assert time.monotonic() < deadline, "the server did not start"
            time.sleep(0.02)
        return p


def accepts(sock: str) -> bool:
    """Does a server accept a connection on the Unix socket ``sock``? (A stale socket file refuses it.)"""
    addr = Address.unix(sock)
    channel = grpc.insecure_channel(addr.target())
    try:
        grpc.channel_ready_future(channel).result(timeout=0.5)
        return True
    except grpc.FutureTimeoutError:
        return False
    finally:
        channel.close()
        addr.release()


def server_pids(sb: Sandbox) -> List[int]:
    """The pids of the `mascc serve` processes of this sandbox (by their command line and cwd)."""
    r = subprocess.run(["pgrep", "-f", "mascc serve --exit-with"], capture_output=True, text=True)
    pids = []
    for line in r.stdout.split():
        pid = int(line)
        cwd = subprocess.run(["lsof", "-a", "-p", str(pid), "-d", "cwd", "-Fn"], capture_output=True, text=True).stdout
        if f"n{sb.main}\n" in cwd:
            pids.append(pid)
    return pids


@pytest.fixture(scope="session")
def bin() -> str:
    return mascc_bin()


@pytest.fixture
def env(monkeypatch: pytest.MonkeyPatch, tmp_path_factory: pytest.TempPathFactory, bin: str) -> Iterator[Path]:
    """A private base directory, and this process's environment pointed at it (the SDK runs mascc with it). MASCC_BIN
    is set to the program the tests use, as the TypeScript tests' helpers do: the SDK finds it there (PATH here leaves
    out the directories that hold `claude` or `codex`, often where an installed mascc is, and an installed mascc is not
    the one under test)."""
    base = Path(tempfile.mkdtemp(prefix="mascc-py-")).resolve()
    for k in list(os.environ):
        if k.startswith("MASCC_") and k != "MASCC_BIN":
            monkeypatch.delenv(k)
    for k in ("CODEX_HOME", "CLAUDE_CONFIG_DIR"):
        monkeypatch.delenv(k, raising=False)
    monkeypatch.setenv("HOME", str(base / "home"))
    monkeypatch.setenv("MASCC_HOME", str(base / "home" / ".mascc"))
    monkeypatch.setenv("GIT_CEILING_DIRECTORIES", str(base))
    monkeypatch.setenv("MASCC_DAEMON", "off")
    monkeypatch.setenv("NO_COLOR", "1")
    monkeypatch.setenv("PATH", safe_path())
    monkeypatch.setenv("MASCC_BIN", bin)
    for k, v in GIT_ENV.items():
        monkeypatch.setenv(k, v)
    try:
        yield base
    finally:
        # Removing the sandbox removes the servers' sockets: they exit at their next tick.
        shutil.rmtree(base, ignore_errors=True)


@pytest.fixture
def sb(env: Path, bin: str) -> Sandbox:
    return Sandbox(env, bin)
