"""The synchronous API against a real `mascc serve`: two agents, read, sync, validate, prepare, commit (landed,
rejected, conflict), abort, leases, and the error codes."""

from __future__ import annotations

import hashlib
import os
import re
import threading
import time
from pathlib import Path
from typing import List, Tuple

import pytest

import mascc
from conftest import Sandbox, git
from helpers import GEOMETRY, GEOMETRY_V2, REPORT, STALE_READS_INTERRUPT, commit_all, edit_foo, read_app, wait_for


def test_a_write_by_one_agent_is_an_invalidation_for_the_other_pushed_and_pulled(sb: Sandbox) -> None:
    with mascc.open(sb.main, policy=STALE_READS_INTERRUPT) as m:
        a = m.begin(sb.wt("a"), agent="alice", session="s-alice")
        b = m.begin(sb.wt("b"), agent="bob", session="s-bob")
        assert a.id is None and mascc.is_workspace_id(a.workspace_id) and a.agent == "alice" and a.session == "s-alice"
        r = b.observe(read_app(sb))
        assert r.txn is not None and b.id == r.txn
        got: List[Tuple[mascc.Warning, mascc.Transaction]] = []
        events: List[mascc.WatchEvent] = []
        seen = threading.Event()

        def on_inv(w: mascc.Warning, t: mascc.Transaction) -> None:
            got.append((w, t))
            seen.set()

        h = m.on_invalidate(on_inv)
        m.on_event(events.append)
        r0 = m.revision()
        a.observe(edit_foo(sb))
        assert m.revision() > r0
        assert seen.wait(10), "no pushed invalidation"
        w, t = got[0]
        assert t is b, "the listener gets the Transaction begin returned"
        assert w.path == "src/app.py" and w.from_.agent == "alice" and w.kind == "stale_read"
        assert w.from_.workspace == str(sb.wt("a"))
        assert w.severity in ("high", "medium", "low", "info") and w.text and w.created_at > 0
        wait_for(lambda: any(e.event == "invalidate" for e in events), what="the invalidate event")
        ev = next(e for e in events if e.event == "invalidate")
        assert ev.session == "s-bob" and ev.path == "src/app.py" and ev.txn == b.id and ev.revision > r0
        # Delivered once: the push took it.
        assert list(b.invalidations()) == []
        assert m.off(h) and not m.off(h)

        # Without a listener: by invalidations().
        a.observe(mascc.WriteObservation("src/app.py", before=sb.read(sb.wt("a"), "src/app.py"), after="def foo(a, b, c):\n    return a\n"))
        ws = b.invalidations()
        assert len(ws) >= 1 and ws[0].path == "src/app.py" and ws.as_of is not None
        text = m.format(ws)
        assert re.match(r"\[mascc\] \d+ warnings? about parallel work in this repository:\n- \[", text), text
        assert "[stale_read]" in text
        assert m.format(mascc.Warnings()) == ""
        assert a.lease() is not None and a.lease().state == mascc.LeaseState.ACTIVE  # type: ignore[union-attr]


def test_read_uncommitted_and_sync(sb: Sandbox) -> None:
    with mascc.open(sb.main) as m:
        a = m.begin(sb.wt("a"), agent="alice")
        b = m.begin(sb.wt("b"), agent="bob")
        b.observe(read_app(sb))
        a.observe(edit_foo(sb))
        u = b.read("src/app.py")
        assert u.kind == "path" and u.path == "src/app.py" and u.target == "src/app.py"
        assert len(u.peers) == 1 and u.peers[0].work.workspace == str(sb.wt("a"))
        assert "def foo(a, b):" in (u.peers[0].file_text or "") and u.text
        sym = b.read("foo")
        assert sym.kind == "symbol"
        with pytest.raises(mascc.MasccError) as e:
            b.read("foo", isolation="serializable")
        assert e.value.code == "unsupported" and e.value.code == mascc.ErrorCode.UNSUPPORTED

        # Nothing landed yet: sync has nothing to merge.
        s = b.sync()
        assert isinstance(s, mascc.SyncSkipped) and s.result == "skipped" and s.reason in list(mascc.SyncSkipReason)
        # a lands an independent change; b merges it.
        git(sb.wt("a"), "checkout", "-q", "--", "src/app.py")
        a.abort(reason="restart")
        sb.write(sb.wt("a"), "src/new.py", "X = 1\n")
        a.observe(mascc.WriteObservation("src/new.py", created=True, after="X = 1\n"))
        commit_all(sb.wt("a"), "new")
        assert a.commit().result == mascc.LandOutcome.LANDED
        s2 = b.sync()
        assert isinstance(s2, mascc.SyncMerged), s2
        assert "src/new.py" in s2.files and s2.head and s2.tip
        assert (sb.wt("b") / "src" / "new.py").exists()


def test_validate_prepare_and_commit_with_expect(sb: Sandbox) -> None:
    with mascc.open(sb.main) as m:
        a = m.begin(sb.wt("a"), agent="alice")
        b = m.begin(sb.wt("b"), agent="bob")
        b.observe(read_app(sb))
        a.observe(edit_foo(sb, "def foo(a, b=0):"))
        commit_all(sb.wt("a"), "foo takes b")
        assert a.validate() == [] or all(f.level != "error" for f in a.validate())
        tip = git(sb.main, "rev-parse", "main")
        p = a.prepare()
        assert p.prepared is True and p.base == tip and p.txn_id == a.id and p.target == "main"
        assert p.summary == "The changes are ready to land in main (validated; its checks run when it lands)."
        assert isinstance(p.revision, int) and p.revision > 0
        # main moves: the conditional commit is a conflict with the current values, and nothing lands.
        sb.write(sb.main, "README.md", "# demo, moved\n")
        commit_all(sb.main, "move main")
        moved = git(sb.main, "rev-parse", "main")
        with pytest.raises(mascc.ConflictError) as e:
            a.commit(expect={"target_tip": p.base, "revision": p.revision})
        assert e.value.code == "conflict" and e.value.target == "main" and e.value.target_tip == moved
        assert isinstance(e.value.revision, int)
        assert git(sb.main, "rev-parse", "main") == moved
        with pytest.raises(mascc.ConflictError):
            a.commit(expect={"targetTip": moved, "revision": 1})
        # With the current values it lands.
        landed = a.commit(expect={"target_tip": moved, "revision": m.revision()})
        assert landed.result == "landed" and landed.result is mascc.LandOutcome.LANDED
        assert landed.attempts == 1 and landed.validated_at[0] == moved and landed.txn_id == p.txn_id
        # Asked for again (its answer lost, or another caller): that landing is the answer, nothing lands twice.
        again = a.commit(dry_run=True)
        assert again.result == "landed" and again.txn_id == p.txn_id, again
        assert again.already_landed is not None and again.already_landed.by == "commit()"
        assert again.already_landed.commit == landed.candidate and isinstance(again.already_landed.at, int)
        assert again.summary == "The changes were already in main: commit() landed them."
        assert git(sb.main, "rev-parse", "main") == landed.candidate


def test_a_commit_is_rejected_with_findings(sb: Sandbox) -> None:
    for rel, text in (("src/geometry.py", GEOMETRY),):
        sb.write(sb.main, rel, text)
    commit_all(sb.main, "geometry")
    for wt in ("a", "b"):
        git(sb.wt(wt), "merge", "-q", "main")
    with mascc.open(sb.main) as m:
        ref = m.begin(sb.wt("a"), agent="refactorer")
        rep = m.begin(sb.wt("b"), agent="reporter")
        rep.observe(mascc.ReadObservation("src/geometry.py", content=GEOMETRY))
        sb.write(sb.wt("b"), "src/report.py", REPORT)
        rep.observe(mascc.WriteObservation("src/report.py", created=True, after=REPORT))
        commit_all(sb.wt("b"), "summary")
        sb.write(sb.wt("a"), "src/geometry.py", GEOMETRY_V2)
        ref.observe(mascc.WriteObservation("src/geometry.py", before=GEOMETRY, after=GEOMETRY_V2))
        commit_all(sb.wt("a"), "area: add a unit")
        assert ref.commit().result == "landed"
        rejected = rep.commit()
        assert rejected.result == mascc.LandOutcome.REJECTED and rejected.reason
        assert rejected.summary.startswith("The changes were not landed in main: src/report.py: "), rejected.summary
        assert rejected.blocking and rejected.blocking[0].kind == "read_version_mismatch"
        f = rejected.blocking[0]
        assert f.path == "src/report.py" and f.txn_id == rep.id and f.severity == "high"
        # The same in validate().
        assert any(x.kind == "read_version_mismatch" for x in rep.validate())


def test_abort(sb: Sandbox) -> None:
    with mascc.open(sb.main) as m:
        a = m.begin(sb.wt("a"))
        with pytest.raises(mascc.MasccError) as e:
            a.abort()
        assert e.value.code == "no-transaction"
        a.observe(edit_foo(sb))
        first = a.id
        r = a.abort(reason="test", redo=True)
        assert r.txn_id == first and r.readers_warned == [] and isinstance(r.released, bool)
        with pytest.raises(mascc.MasccError) as e2:
            a.prepare()
        assert e2.value.code == "no-transaction"
        a.observe(mascc.ReadObservation("README.md"))
        assert a.id is not None and a.id != first


def test_a_lease_that_expires_makes_the_transaction_expired_and_still_landable(sb: Sandbox) -> None:
    with mascc.open(sb.main, lease_ttl=None) as m:
        a = m.begin(sb.wt("a"), agent="alice", session="s-alice")
        a.observe(edit_foo(sb, "def foo(a, b=0):"))
        commit_all(sb.wt("a"), "foo")
        events: List[mascc.WatchEvent] = []
        m.on_event(events.append)
        g = m.lease_grant("s-alice", ttl=0.3)
        assert g.session == "s-alice" and g.ttl == 0.3
        assert m.lease_keepalive(g.lease).lease == g.lease
        assert [l.session for l in m.status().leases] == ["s-alice"]
        wait_for(lambda: any(e.event == "lease_expired" for e in events), what="lease_expired")
        wait_for(lambda: any(e.event == "expire" and e.txn == a.id for e in events), what="expire")
        lease = a.lease()
        assert lease is not None and lease.state == "expired"
        with pytest.raises(mascc.MasccError) as e:
            m.lease_keepalive(g.lease)
        assert e.value.code == mascc.ErrorCode.LEASE_EXPIRED
        landed = a.commit()
        assert landed.result == "landed", landed


def test_the_sessions_leases_are_kept_alive_and_revoked(sb: Sandbox) -> None:
    with mascc.open(sb.main, lease_ttl=0.3) as m:
        a = m.begin(sb.wt("a"), session="s-alice")
        a.observe(edit_foo(sb))
        time.sleep(1.2)  # four TTLs, without a call of ours: the supervisor's keepalives hold it
        leases = m.status().leases
        assert [l.session for l in leases] == ["s-alice"]
        lease = a.lease()
        assert lease is not None and lease.state == "active"
        r = m.lease_revoke(leases[0].lease)
        assert r.expired == [a.id]
        assert a.lease().state == "expired"  # type: ignore[union-attr]
        with pytest.raises(mascc.MasccError) as e:
            m.lease_grant("s", ttl=-1)
        assert e.value.code == "invalid"


def test_begin_with_a_workspace_an_id_or_a_path(sb: Sandbox) -> None:
    with mascc.open(sb.main) as m:
        ws = m.workspaces.register("git-worktree", str(sb.wt("a")))
        by_path = m.begin(sb.wt("a") / "src", agent="alice")  # any directory inside it
        by_str = m.begin(str(sb.wt("a")))
        by_ws = m.begin(ws)
        by_id = m.begin(ws.id)
        assert {t.workspace_id for t in (by_path, by_str, by_ws, by_id)} == {ws.id}
        # No session given: one per workspace, sha1("sdk:" + its locator), the first 16 hex digits.
        session = hashlib.sha1(f"sdk:{ws.locator}".encode()).hexdigest()[:16]
        assert {t.session for t in (by_path, by_str, by_ws, by_id)} == {session}
        r = by_ws.observe(mascc.ReadObservation("src/app.py"))
        assert r.txn is not None and by_id.lease() is not None
        b = m.begin(sb.wt("b"))
        assert b.workspace_id != ws.id and mascc.is_workspace_id(b.workspace_id)
        with pytest.raises(mascc.MasccError) as e:
            m.begin("ws-ffffffffffffffff")
        assert e.value.code == mascc.ErrorCode.NOT_A_WORKSPACE


def test_workspaces_register_a_clone_the_harness_made(sb: Sandbox) -> None:
    # The harness makes the repository's shared remote and a clone of it with plain git; mascc registers it.
    remote = sb.base / "remote.git"
    git(sb.base, "clone", "-q", "--bare", str(sb.main), str(remote))
    c = sb.base / "wt-c"
    git(sb.base, "clone", "-q", str(remote), str(c))
    git(c, "checkout", "-q", "-b", "c")
    with mascc.open(sb.main) as m:
        ws = m.workspaces.register("clone", str(c))
        assert ws.kind == "clone" and mascc.is_workspace_id(ws.id) and ws.locator == str(c.resolve())
        assert m.workspaces.register("clone", str(c)) == ws, "registering again gives the same"
        assert ws.id in {w.id for w in m.workspaces.list("clone")}
        assert m.begin(ws).workspace_id == ws.id
        assert m.begin(c).workspace_id == ws.id, "a path inside the clone is the clone"
        assert git(c, "config", "--get", "mascc.workspace") == ws.id
        assert ws.id in git(sb.main, "ls-remote", str(remote), "refs/mascc/wip/*"), "its state is published"
        # A clone of another remote is refused.
        other = sb.base / "other.git"
        git(sb.base, "init", "-q", "--bare", str(other))
        d = sb.base / "wt-d"
        git(sb.base, "clone", "-q", str(remote), str(d))
        git(d, "remote", "set-url", "origin", str(other))
        with pytest.raises(mascc.MasccError) as e:
            m.workspaces.register("clone", str(d))
        assert e.value.code == "not-a-workspace"


def test_workspaces_register_and_list(sb: Sandbox) -> None:
    with mascc.open(sb.main) as m:
        ws = m.workspaces.register("git-worktree", str(sb.wt("a") / "src"), owner="s-alice")
        assert isinstance(ws, mascc.Workspace) and mascc.is_workspace_id(ws.id)
        assert ws.kind == "git-worktree" and ws.locator == str(sb.wt("a")) and ws.machine and ws.repository
        assert m.workspaces.register("git-worktree", str(sb.wt("a"))) == ws, "registering again gives the same"
        with pytest.raises(mascc.MasccError) as e:
            m.workspaces.register("sandbox", "box-7")
        assert e.value.code == mascc.ErrorCode.UNSUPPORTED
        with pytest.raises(mascc.MasccError) as e:
            m.workspaces.register("git-worktree", "/")
        assert e.value.code == "not-a-workspace"
        listed = m.workspaces.list()
        assert ws in listed and all(isinstance(w, mascc.Workspace) for w in listed)
        b = m.workspaces.register("git-worktree", str(sb.wt("b")))
        assert {ws.id, b.id} <= {w.id for w in m.workspaces.list()}
        assert {w.id for w in m.workspaces.list("git-worktree")} == {w.id for w in m.workspaces.list()}
        assert m.workspaces.list("sandbox") == []


def test_error_codes(env: Path, bin: str) -> None:
    (env / "plain").mkdir()
    with pytest.raises(mascc.MasccError) as e:
        mascc.open(env / "plain")
    assert e.value.code == "not-a-repository"
    with pytest.raises(mascc.MasccError) as e:
        mascc.open(env / "nowhere")
    assert e.value.code == "not-a-repository"
    (env / "s").mkdir()
    sb = Sandbox(env / "s", bin, setup=False)
    with pytest.raises(mascc.MasccError) as e:
        mascc.open(sb.main, create=False)
    assert e.value.code == mascc.ErrorCode.NOT_ENABLED
    assert not os.path.isdir(sb.state_dir)
    with pytest.raises(mascc.PolicyError) as pe:
        mascc.open(sb.main, policy={"warn": {"max_per_delivery": "lots"}})
    assert pe.value.code == "policy" and "max_per_delivery" in pe.value.message
    assert os.path.isdir(sb.state_dir), "create (the default) enabled mascc"
    m = mascc.open(sb.main, policy={"warn": {"uncommitted": False}})
    try:
        with pytest.raises(mascc.MasccError) as e:
            m.begin("/")
        assert e.value.code == "not-a-workspace"
        b = m.begin(sb.wt("b"))
        with pytest.raises(mascc.MasccError) as e:
            b.read("src/app.py")
        assert e.value.code == "uncommitted-off"
        with pytest.raises(mascc.MasccError) as e:
            b.commit()
        assert e.value.code == "no-transaction"
    finally:
        m.close()
        m.close()  # twice is fine
    for call in (m.revision, lambda: m.begin(sb.wt("a")), b.invalidations, lambda: m.on_event(print)):
        with pytest.raises(mascc.MasccError) as e:
            call()  # type: ignore[operator]
        assert e.value.code == "closed"


def test_a_warning_has_its_envelope_and_a_filter_keeps_the_others_queued(sb: Sandbox) -> None:
    with mascc.open(sb.main) as m:
        a = m.begin(sb.wt("a"), agent="alice", session="s-alice")
        b = m.begin(sb.wt("b"), agent="bob", session="s-bob")
        b.observe(read_app(sb))
        a.observe(edit_foo(sb))
        # b only read it: the stale read is in the digest (spec/policy.md "Signals"), not in what interrupts.
        assert list(b.invalidations()) == []
        # A filter that does not match: nothing sent, nothing taken.
        assert list(b.invalidations(filter=mascc.WarningFilter(paths=["docs/"]), digest=True)) == []
        assert list(b.invalidations(filter=mascc.WarningFilter(kinds=["ww"]), digest=True)) == []
        ws = b.invalidations(filter=mascc.WarningFilter(paths=["src/"], names=["foo"]), digest=True)
        assert len(ws) == 1
        w = ws[0]
        e = w.envelope
        assert e is not None and e.state == "uncommitted" and e.who.workspace == "wt-a" and e.who.agent == "alice"
        assert e.order is not None and e.order.relation == "after-read" and e.order.change is not None and e.order.read is not None
        assert e.merged is False and e.blocks_landing is False
        assert e.why_you and e.why_you[0].path == "src/app.py" and e.why_you[0].how == "read"
        assert w.delivery == "digest" and w.hunks == [] and w.more_hunks == 0
        text = m.format(ws)
        assert "\n  Their work: uncommitted" in text and "\n  For you: What you read in src/app.py does not have their change: they have not landed it." in text
        assert w.to_json()["envelope"]["whyYou"][0]["how"] == "read"
