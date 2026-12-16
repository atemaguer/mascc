"""A warning about another host's work (spec/distributed.md §2 "Another host's work in a warning"): two hosts, each
with its own state directory and ``MASCC_MACHINE`` and its own bare repository cloned from one bare remote, an
attached work on each, ``mascc sync --once`` between them. The warning's envelope names the other work's host and its
global id (``who.host``, ``who.work``); no text names them."""

from __future__ import annotations

import os
import subprocess
from pathlib import Path
from typing import Any, Callable, Dict, Optional, Tuple

import pytest

import mascc
from conftest import Sandbox, git

X = "".join(f"line {i} of x\n" for i in range(1, 31))


class Host:
    """A host: its state directory and machine name, its bare repository cloned from the remote."""

    def __init__(self, sb: Sandbox, remote: Path, name: str) -> None:
        self.sb, self.name = sb, name
        self.home = sb.base / f"host-{name}" / ".mascc"
        self.home.mkdir(parents=True)
        self.repo = sb.base / f"host-{name}" / "repo.git"
        git(sb.base, "clone", "-q", "--bare", str(remote), str(self.repo))
        self.mascc("setup", "--no-hooks")

    def env(self) -> Dict[str, str]:
        return {"MASCC_HOME": str(self.home), "MASCC_MACHINE": self.name}

    def mascc(self, *args: str) -> str:
        r = subprocess.run([self.sb.bin, *args], cwd=self.repo, env={**os.environ, **self.env()}, capture_output=True, text=True, timeout=120)
        assert r.returncode == 0, f"mascc {args} on {self.name}: {r.stdout}{r.stderr}"
        return r.stdout

    def attach(self, base: str, task: str, agent: str) -> Tuple[Path, str]:
        """A checkout of ``base`` attached for ``task``: its directory and workspace id."""
        d = self.sb.base / f"host-{self.name}" / "attempt"
        self.sb.write(d, "src/x.txt", X)
        ws = self.mascc("workspace", "attach", str(d), "--repo", str(self.repo), "--base", base, "--task", task, "--agent", agent).strip()
        return d, ws


_n = [0]


def tool_call(m: mascc.Mascc, cwd: Path, ws: str, agent: str, task: str, tool: str, tool_input: Dict[str, Any], run: Optional[Callable[[], None]] = None) -> None:
    """One Claude Code tool call of an attached work's agent through the server's hook (what a host logs and syncs)."""
    _n[0] += 1
    for event in ("PreToolUse", "PostToolUse"):
        if event == "PostToolUse" and run:
            run()
        p: Dict[str, Any] = {"hook_event_name": event, "session_id": f"s-{agent}", "cwd": str(cwd), "transcript_path": f"{cwd}/.t.jsonl", "permission_mode": "default", "tool_name": tool, "tool_input": tool_input, "tool_use_id": f"toolu_hosts_{_n[0]}"}
        if event == "PostToolUse":
            p["tool_response"] = {"success": True}
        r = m.hook(p, agent=agent, task=task, workspace=ws)
        assert r.exit == 0, r.stderr


def test_a_warning_about_another_hosts_work_names_its_host_and_global_id(env: Path, bin: str, monkeypatch: pytest.MonkeyPatch) -> None:
    sb = Sandbox(env, bin, files={"src/x.txt": X, "README.md": "# demo\n"}, setup=False)
    remote = sb.base / "remote.git"
    git(sb.base, "clone", "-q", "--bare", str(sb.main), str(remote))
    base = git(remote, "rev-parse", "main")
    ha, hb = Host(sb, remote, "ha"), Host(sb, remote, "hb")
    da, wa = ha.attach(base, "t/alice-x", "alice")
    db, wb = hb.attach(base, "t/bob-x", "bob")

    def on(h: Host) -> None:
        for k, v in h.env().items():
            monkeypatch.setenv(k, v)

    def edit(m: mascc.Mascc, d: Path, ws: str, who: str) -> None:
        tool_call(m, d, ws, who, f"t/{who}-x", "Read", {"file_path": str(d / "src/x.txt")})
        new = f"{who} rewrote line 12\n"
        tool_call(m, d, ws, who, f"t/{who}-x", "Edit", {"file_path": str(d / "src/x.txt"), "old_string": "line 12 of x\n", "new_string": new},
                  run=lambda: sb.write(d, "src/x.txt", X.replace("line 12 of x\n", new)))

    # Bob on hb, then Alice on ha, both rewrite line 12; hb applies ha's log.
    on(hb)
    with mascc.open(hb.repo) as m:
        edit(m, db, wb, "bob")
    on(ha)
    with mascc.open(ha.repo) as m:
        edit(m, da, wa, "alice")
    ha.mascc("sync", "--once")
    hb.mascc("sync", "--once")
    on(hb)
    with mascc.open(hb.repo) as m:
        bob = m.begin(wb, agent="bob", task="t/bob-x", session="s-bob")
        ws = bob.invalidations(digest=True)
        w = next(w for w in ws if w.path == "src/x.txt")
        e = w.envelope
        assert e is not None and e.who.agent == "alice", w
        assert e.who.host == "ha", e
        assert e.who.work is not None and e.who.work.startswith("ha:"), e
        assert e.to_json()["who"]["host"] == "ha"
        text = m.format(ws)
        assert e.who.work not in text, text


def test_an_agent_that_reports_only_through_observe_is_warned_about_on_the_other_host(env: Path, bin: str, monkeypatch: pytest.MonkeyPatch) -> None:
    """Work reported through the SDK alone (``begin`` and ``observe``, no hook) is in its host's log and syncs, as hook
    events do (spec/distributed.md §3 "The log format", spec/sdk.md): each host's agent, still at work (its SDK open), is
    warned about the other's after ``mascc sync --once``, both ways."""
    sb = Sandbox(env, bin, files={"src/x.txt": X, "README.md": "# demo\n"}, setup=False)
    remote = sb.base / "remote.git"
    git(sb.base, "clone", "-q", "--bare", str(sb.main), str(remote))
    base = git(remote, "rev-parse", "main")
    ha, hb = Host(sb, remote, "ha"), Host(sb, remote, "hb")
    da, wa = ha.attach(base, "t/alice-x", "alice")
    db, wb = hb.attach(base, "t/bob-x", "bob")

    def on(h: Host) -> None:
        for k, v in h.env().items():
            monkeypatch.setenv(k, v)

    def edit(m: mascc.Mascc, d: Path, ws: str, who: str) -> mascc.Transaction:
        """The agent reads x and rewrites its line 12, told to mascc only through observe()."""
        t = m.begin(ws, agent=who, task=f"t/{who}-x", session=f"s-{who}")
        t.observe(mascc.ReadObservation("src/x.txt", content=X))
        new = X.replace("line 12 of x\n", f"{who} rewrote line 12\n")
        sb.write(d, "src/x.txt", new)
        t.observe(mascc.WriteObservation("src/x.txt", before=X, after=new))
        return t

    def told(m: mascc.Mascc, t: mascc.Transaction, h: Host, other: str, other_host: str) -> None:
        got = t.invalidations(digest=True)
        w = next((w for w in got if w.path == "src/x.txt"), None)
        assert w is not None and w.envelope is not None, f"{t.agent} on {h.name} is told about {other}'s work: {list(got)}"
        assert w.envelope.who.agent == other and w.envelope.who.host == other_host, w.envelope
        assert w.envelope.who.work is not None and w.envelope.who.work.startswith(f"{other_host}:"), w.envelope
        assert w.envelope.who.work not in m.format(got)

    # Both agents stay at work (an SDK closed ends its sessions' leases, and an expired work's undelivered warnings are
    # withdrawn, on one machine as on two).
    on(hb)
    with mascc.open(hb.repo) as mb:
        bob = edit(mb, db, wb, "bob")
        on(ha)
        with mascc.open(ha.repo) as ma:
            alice = edit(ma, da, wa, "alice")
            # ha pushes alice's log; hb applies it and pushes bob's; ha applies bob's.
            ha.mascc("sync", "--once")
            hb.mascc("sync", "--once")
            ha.mascc("sync", "--once")
            told(mb, bob, hb, "alice", "ha")
            told(ma, alice, ha, "bob", "hb")
