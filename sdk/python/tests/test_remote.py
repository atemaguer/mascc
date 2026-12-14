"""A coordinator on another machine (spec/grpc.md "Transport", "Authentication"; docs/several-machines.md): the client
reaches it over TCP with TLS and a bearer token, given as options of ``open`` or as ``MASCC_SERVER``, ``MASCC_TOKEN``
and ``MASCC_CA`` (or named by a clone joined with ``mascc workspace join``), and nothing else of its API changes.

One host simulates two machines: the coordinator (the sandbox's repository, ``mascc serve --listen`` on localhost) and
machine m2, with its own HOME, state directory and ``MASCC_MACHINE``, and a clone of the shared remote joined to the
coordinator. The SDK runs in this process as m2."""

from __future__ import annotations

import os
import sqlite3
import subprocess
from pathlib import Path
from typing import Dict, Iterator, Tuple

import pytest

import mascc
from conftest import Sandbox

GEO_OLD = "def foo(a):\n    return a\n"
GEO_NEW = "def foo(a, b):\n    return a\n"


class Coordinator:
    def __init__(self, sb: Sandbox) -> None:
        self.sb = sb
        r = sb.mascc("serve", "--tls-init")
        assert r.returncode == 0, r.stderr
        self.ca = r.stdout.strip()
        self.tokens = {u: sb.mascc("serve", "--token-add", u).stdout.strip() for u in ("alice", "bob")}
        self.remote = sb.mascc("workspace", "remote").stdout.strip()
        self.state_dir = sb.state_dir
        self.proc = subprocess.Popen(
            [sb.bin, "serve", "--exit-with", str(os.getpid()), "--listen", "127.0.0.1:0"],
            cwd=sb.main, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True,
        )
        assert self.proc.stderr is not None
        line = self.proc.stderr.readline()
        at = line.find("https://127.0.0.1:")
        assert at >= 0, line
        port = ""
        for ch in line[at + 18:]:
            if not ch.isdigit():
                break
            port += ch
        self.server = "127.0.0.1:" + port

    def stop(self) -> None:
        self.proc.kill()
        self.proc.wait()


def join(c: Coordinator, base: Path, name: str, user: str) -> Tuple[Path, Dict[str, str]]:
    """A clone on machine `name`, joined as `user`: its directory, and the machine's environment."""
    home = base / name / "home"
    home.mkdir(parents=True)
    env = dict(os.environ, HOME=str(home), MASCC_HOME=str(home / ".mascc"), MASCC_MACHINE=name, MASCC_FORWARD_LINGER_MS="2000")
    d = base / name / "clone"
    r = subprocess.run(
        [c.sb.bin, "workspace", "join", str(d), "--server", c.server, "--remote", c.remote, "--token", c.tokens[user], "--ca", c.ca, "--branch", name, "--agent", "none"],
        cwd=base, env=env, capture_output=True, text=True, timeout=120,
    )
    assert r.returncode == 0, r.stdout + r.stderr
    return d.resolve(), env


@pytest.fixture
def net(sb: Sandbox, env: Path, monkeypatch: pytest.MonkeyPatch) -> Iterator[Tuple[Coordinator, Path, Dict[str, str]]]:
    c = Coordinator(sb)
    clone, m2 = join(c, env, "m2", "bob")
    # From here on this process is machine m2.
    for k in ("HOME", "MASCC_HOME", "MASCC_MACHINE"):
        monkeypatch.setenv(k, m2[k])
    try:
        yield c, clone, m2
    finally:
        c.stop()


def test_open_with_server_token_and_ca_and_work_in_a_joined_clone(net: Tuple[Coordinator, Path, Dict[str, str]]) -> None:
    c, clone, _ = net
    with mascc.open(clone, server=c.server, token=c.tokens["bob"], ca=c.ca) as m:
        t = m.begin(clone, agent="bob")
        assert t.workspace_id.startswith("ws-")
        t.observe(mascc.ReadObservation("src/app.py", content=(clone / "src/app.py").read_text()))
        before = (clone / "src/app.py").read_text()
        after = before.replace("def foo(a):", "def foo(a, b):")
        (clone / "src/app.py").write_text(after)
        t.observe(mascc.WriteObservation("src/app.py", before=before, after=after))
        findings = t.validate(live=True)
        assert isinstance(findings, list)
        assert t.lease() is not None
    # The coordinator recorded it, by machine m2, owned by bob.
    db = sqlite3.connect(f"file:{os.path.join(c.state_dir, 'state.db')}?mode=ro", uri=True)
    try:
        assert db.execute("SELECT machine, user FROM workspace WHERE kind = 'clone'").fetchall() == [("m2", "bob")]
        assert db.execute("SELECT COUNT(*) FROM call").fetchone()[0] == 2
    finally:
        db.close()


def test_the_environment_or_the_joined_clone_names_the_coordinator(net: Tuple[Coordinator, Path, Dict[str, str]], monkeypatch: pytest.MonkeyPatch) -> None:
    c, clone, _ = net
    # The joined clone's own config: no option, no environment.
    with mascc.open(clone) as m:
        assert m.begin(clone).workspace_id.startswith("ws-")
    monkeypatch.setenv("MASCC_SERVER", c.server)
    monkeypatch.setenv("MASCC_TOKEN", c.tokens["bob"])
    monkeypatch.setenv("MASCC_CA", c.ca)
    with mascc.open(clone) as m:
        assert m.revision() >= 0


def test_no_token_or_a_wrong_one_or_an_untrusted_certificate_is_refused(net: Tuple[Coordinator, Path, Dict[str, str]], tmp_path: Path) -> None:
    c, clone, _ = net
    with pytest.raises(mascc.MasccError) as e:
        mascc.open(clone, server=c.server, token="0123456789abcdef0123456789abcdef", ca=c.ca)
    assert e.value.code == "unauthenticated"
    # The joined clone keeps its token: without one, a directory that is not a joined clone.
    plain = tmp_path / "plain"
    plain.mkdir()
    with pytest.raises(mascc.MasccError) as e:
        mascc.open(plain, server=c.server, ca=c.ca)
    assert e.value.code == "unauthenticated"
    # Another self-signed certificate (another repository's): the server's is not signed by it.
    repo = tmp_path / "other"
    repo.mkdir()
    subprocess.run(["git", "init", "-q"], cwd=repo, check=True)
    assert subprocess.run([c.sb.bin, "setup", "--no-hooks"], cwd=repo, capture_output=True).returncode == 0
    other = subprocess.run([c.sb.bin, "serve", "--tls-init"], cwd=repo, capture_output=True, text=True).stdout.strip()
    assert os.path.exists(other)
    with pytest.raises(mascc.MasccError) as e:
        mascc.open(clone, server=c.server, token=c.tokens["bob"], ca=other)
    assert e.value.code == "connection"


def test_another_users_workspace_is_refused(net: Tuple[Coordinator, Path, Dict[str, str]], env: Path) -> None:
    c, clone, _ = net
    with mascc.open(clone, server=c.server, token=c.tokens["alice"], ca=c.ca) as m:
        with pytest.raises(mascc.MasccError) as e:
            t = m.begin(clone)
            t.observe(mascc.ReadObservation("src/app.py", content="x\n"))
        assert e.value.code == "forbidden"


def test_a_joined_clone_publishes_with_the_publish_call_without_the_mascc_binary(net: Tuple[Coordinator, Path, Dict[str, str]]) -> None:
    """The SDK on a machine with git and no mascc binary: its clone's state (a commit of its own, and an uncommitted
    change) reaches the coordinator through ``Publish``."""
    c, clone, _ = net
    subprocess.run(["git", "-C", str(clone), "commit", "-q", "--allow-empty", "-m", "bob: a commit of the clone"], check=True)
    head = subprocess.run(["git", "-C", str(clone), "rev-parse", "HEAD"], capture_output=True, text=True, check=True).stdout.strip()
    with mascc.open(clone, server=c.server, token=c.tokens["bob"], ca=c.ca, mascc=str(clone / "no-such-mascc")) as m:
        t = m.begin(clone, agent="bob")
        before = (clone / "src/app.py").read_text()
        after = before.replace("def foo(a):", "def foo(a, b):")
        (clone / "src/app.py").write_text(after)
        (clone / "src/new.py").write_text("x = 1\n")
        t.observe(mascc.WriteObservation("src/app.py", before=before, after=after))
    # The coordinator has the state: its work-in-progress commit, on the clone's HEAD, with both files.
    db = sqlite3.connect(f"file:{os.path.join(c.state_dir, 'state.db')}?mode=ro", uri=True)
    try:
        ws = db.execute("SELECT id FROM workspace WHERE kind = 'clone'").fetchone()[0]
    finally:
        db.close()
    git = lambda *a: subprocess.run(["git", "-C", str(c.sb.main), *a], capture_output=True, text=True, check=True).stdout.strip()
    wip = git("rev-parse", f"refs/mascc/wip/{ws}")
    assert git("rev-parse", f"{wip}^") == head
    assert "def foo(a, b):" in git("show", f"{wip}:src/app.py")
    assert git("show", f"{wip}:src/new.py") == "x = 1"
    assert "Mascc-Branch: m2" in git("log", "-1", "--format=%B", wip)
    # And on the shared remote, where it reads the latest state from.
    assert subprocess.run(["git", "ls-remote", c.remote, f"refs/mascc/wip/{ws}"], capture_output=True, text=True, check=True).stdout.split()[0] == wip
