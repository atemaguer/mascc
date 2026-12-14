"""Finding and starting the server: auto-start, a server started by another client reused, concurrent starts,
reconnection after the server is killed (leases granted again, the watch resumed from the last revision seen),
auto_start=False, which calls are retried when a connection drops, and `compacted`."""

from __future__ import annotations

import json
import os
import shutil
import signal
import socket
import tempfile
import subprocess
import threading
import time
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple

import pytest

import mascc
from conftest import Sandbox, server_pids
from helpers import STALE_READS_INTERRUPT, edit_foo, read_app, wait_for


def alive(pid: int) -> bool:
    try:
        # A server this process started is its child: reap it once it exits (else a zombie answers kill(0)).
        if os.waitpid(pid, os.WNOHANG)[0] == pid:
            return False
    except ChildProcessError:
        pass
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    return True


def test_auto_start_starts_a_server_that_exits_with_its_socket(sb: Sandbox) -> None:
    assert not os.path.exists(sb.socket)
    m = mascc.open(sb.main)
    try:
        hello = m.server
        assert hello is not None and hello.server == f"mascc/{hello.version}"
        assert hello.store == os.path.join(sb.state_dir, "state.db") and m.state_dir == sb.state_dir
        assert alive(hello.pid) and server_pids(sb) == [hello.pid]
        st = m.status()
        assert st.pid == hello.pid and st.grpc_calls >= 2 and st.grpc_connections >= 1 and st.connections == st.grpc_connections
    finally:
        m.close()
    assert alive(hello.pid), "closing a client does not stop the server"
    os.unlink(sb.socket)  # as when the sandbox is removed
    wait_for(lambda: not alive(hello.pid), what="the server to exit with its socket")


def test_a_server_started_by_another_client_is_reused(sb: Sandbox) -> None:
    p = sb.serve()
    try:
        with mascc.open(sb.main, auto_start=False) as m1, mascc.open(sb.main) as m2:
            assert m1.server is not None and m2.server is not None
            assert m1.server.pid == p.pid == m2.server.pid
            assert server_pids(sb) == [p.pid]
            st = m1.status()
            assert st.grpc_calls >= 3  # both clients' Open, and this Status
            assert st.grpc_connections == 2 and st.connections == 2
    finally:
        p.terminate()
        p.wait(10)


def test_concurrent_opens_start_one_server(sb: Sandbox) -> None:
    ms: List[mascc.Mascc] = []
    errors: List[BaseException] = []

    def go() -> None:
        try:
            ms.append(mascc.open(sb.main))
        except BaseException as e:
            errors.append(e)

    ts = [threading.Thread(target=go) for _ in range(4)]
    for t in ts:
        t.start()
    for t in ts:
        t.join()
    try:
        assert errors == []
        pids = {m.server.pid for m in ms if m.server}
        assert len(pids) == 1 and server_pids(sb) == list(pids)
    finally:
        for m in ms:
            m.close()


def test_auto_start_off_raises_a_clear_error(sb: Sandbox) -> None:
    with pytest.raises(mascc.MasccConnectionError) as e:
        mascc.open(sb.main, auto_start=False)
    assert e.value.code == "connection" and e.value.code == mascc.ErrorCode.CONNECTION
    assert "no mascc server answers" in e.value.message and "auto_start" in e.value.message
    assert server_pids(sb) == []


def test_a_missing_mascc_program_is_a_connection_error(sb: Sandbox) -> None:
    with pytest.raises(mascc.MasccConnectionError) as e:
        mascc.open(sb.main, mascc="/nonexistent/mascc")
    assert "not found: tried /nonexistent/mascc (from the `mascc` option)" in e.value.message


def test_a_missing_mascc_program_says_what_was_tried(sb: Sandbox, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("MASCC_BIN", str(sb.base / "no-such-mascc"))
    with pytest.raises(mascc.MasccConnectionError) as e:
        mascc.open(sb.main)
    assert f"tried {sb.base / 'no-such-mascc'} (from MASCC_BIN)" in e.value.message
    monkeypatch.delenv("MASCC_BIN")
    monkeypatch.setenv("PATH", str(sb.base / "empty"))
    with pytest.raises(mascc.MasccConnectionError) as e:
        mascc.open(sb.main)
    assert "tried `mascc` on PATH (the default: no `mascc` option, MASCC_BIN not set)" in e.value.message
    assert "MASCC_BIN" in e.value.message and "`mascc` option" in e.value.message


def test_after_the_server_is_killed_the_client_starts_another_and_carries_on(sb: Sandbox) -> None:
    with mascc.open(sb.main, policy=STALE_READS_INTERRUPT) as m:
        a = m.begin(sb.wt("a"), agent="alice", session="s-alice")
        b = m.begin(sb.wt("b"), agent="bob", session="s-bob")
        b.observe(read_app(sb))
        got: List[mascc.Warning] = []
        errors: List[BaseException] = []
        m.on_error(errors.append)
        m.on_invalidate(lambda w, t: got.append(w))
        old = m.server.pid  # type: ignore[union-attr]
        os.kill(old, signal.SIGKILL)
        wait_for(lambda: not alive(old), what="the server to die")
        # The supervisor reconnects (leases and a watch need it): a new server, the leases granted again.
        wait_for(lambda: m.server is not None and m.server.pid != old, what="a new server")
        assert sorted(l.session for l in m.status().leases) == ["s-alice", "s-bob"]
        # The watch was resumed: alice's write reaches bob as a push.
        a.observe(edit_foo(sb))
        wait_for(lambda: bool(got), what="the pushed invalidation")
        assert got[0].path == "src/app.py"
        assert a.commit(dry_run=True).result in ("would-land", "rejected")
        assert server_pids(sb) == [m.server.pid]  # type: ignore[union-attr]


def test_the_watch_resumes_from_the_last_revision_seen(sb: Sandbox) -> None:
    p = sb.serve()
    with mascc.open(sb.main, auto_start=False, lease_ttl=None) as m:
        a = m.begin(sb.wt("a"), session="s-alice")
        a.observe(edit_foo(sb))
        events: List[mascc.WatchEvent] = []
        errors: List[BaseException] = []
        m.on_error(errors.append)
        m.on_event(events.append)
        p.send_signal(signal.SIGKILL)
        p.wait(10)
        # No server now: a command works on the store itself (an abort event), then another client's server starts.
        r = sb.mascc("abort", cwd=sb.wt("a"))
        assert r.returncode == 0, r.stderr
        wait_for(lambda: bool(errors), what="the reconnection to fail (auto_start=False)")
        assert all(getattr(e, "code", None) == "connection" for e in errors)
        p2 = sb.serve()
        try:
            try:
                wait_for(lambda: any(e.event == "abort" and e.txn == a.id for e in events), what="the abort event")
            except AssertionError:
                raise AssertionError(f"{[(e.event, e.revision, e.txn) for e in events]} cursor={m._cursor} server={m.server} errors={errors} a={a.id} p2={p2.pid}")
            assert m.server is not None and m.server.pid == p2.pid
        finally:
            p2.terminate()
            p2.wait(10)


def test_a_compacted_watch_starts_again_from_the_compact_revision(sb: Sandbox) -> None:
    p = sb.serve("--history", "3", "--tick", "20")
    try:
        with mascc.open(sb.main, auto_start=False, lease_ttl=None, policy=STALE_READS_INTERRUPT) as m:
            a = m.begin(sb.wt("a"), session="s-alice")
            b = m.begin(sb.wt("b"), session="s-bob")
            b.observe(read_app(sb))
            for i in range(3):
                a.observe(edit_foo(sb, f"def foo(a, b{i}):"))
                sb.write(sb.wt("a"), "src/app.py", sb.read(sb.main, "src/app.py"))
            errors: List[BaseException] = []
            m.on_error(errors.append)
            got: List[mascc.Warning] = []
            m._cursor = 1  # as after a long disconnection: the server no longer keeps revision 1
            m.on_invalidate(lambda w, t: got.append(w))
            wait_for(lambda: bool(got), what="the state read again")
            assert errors == []
            assert m._watch is not None and (m._cursor or 0) > 1
    finally:
        p.terminate()
        p.wait(10)


# ---------------------------------------------------------------- a scripted server: what is retried


class FakeServer:
    """A scripted mascc.v1 server behind a proxy on the sandbox's socket. It answers Open, Begin, Revision and
    Invalidations; the proxy drops every connection, without an answer, at the first Invalidations and at every
    Observe (the call reached the server: its answer is lost)."""

    def __init__(self, path: str) -> None:
        import grpc
        from concurrent import futures

        from mascc.v1 import mascc_pb2 as pb
        from mascc.v1 import mascc_pb2_grpc as pbg

        self.ops: List[str] = []
        self.dropped_invalidations = False
        self.tmp = tempfile.mkdtemp(prefix="mascc-fake-", dir="/tmp")
        backend = os.path.join(self.tmp, "b.sock")
        fake = self

        class Servicer(pbg.MasccServicer):  # type: ignore[misc]
            def Open(self, req: Any, ctx: Any) -> Any:
                fake.ops.append("open")
                return pb.OpenResponse(header=pb.ResponseHeader(revision=5), server="fake/0", version="0.0.0", store="/fake/state.db", pid=1)

            def Begin(self, req: Any, ctx: Any) -> Any:
                fake.ops.append("begin")
                return pb.BeginResponse(header=pb.ResponseHeader(revision=5), txn={"workspace_id": "ws-0123456789abcdef", "session": "s"})

            def Revision(self, req: Any, ctx: Any) -> Any:
                fake.ops.append("revision")
                return pb.RevisionResponse(header=pb.ResponseHeader(revision=5))

            def Invalidations(self, req: Any, ctx: Any) -> Any:
                fake.ops.append("invalidations")
                if not fake.dropped_invalidations:
                    fake.dropped_invalidations = True
                    fake.drop()
                return pb.InvalidationsResponse(header=pb.ResponseHeader(revision=5), more=0, as_of=5)

            def Observe(self, req: Any, ctx: Any) -> Any:
                fake.ops.append("observe")
                fake.drop()
                return pb.ObserveResponse(header=pb.ResponseHeader(revision=5))

            def Commit(self, req: Any, ctx: Any) -> Any:
                # The first is lost (its answer dropped); the one sent again finds the work landed.
                fake.ops.append("commit")
                if fake.ops.count("commit") == 1:
                    fake.drop()
                from mascc.v1 import txn_pb2 as tpb

                return pb.CommitResponse(
                    header=pb.ResponseHeader(revision=6),
                    result=tpb.LandResult(
                        txn_id=1, target="main", result=tpb.LAND_OUTCOME_LANDED, summary="The changes were already in main: commit() landed them.",
                        already_landed=tpb.AlreadyLanded(by="commit()", at=7, commit="c0ffee"),
                    ),
                )

        self.server = grpc.server(futures.ThreadPoolExecutor(max_workers=4))
        pbg.add_MasccServicer_to_server(Servicer(), self.server)  # type: ignore[no-untyped-call]
        self.server.add_insecure_port("unix:" + backend)
        self.server.start()
        self.backend = backend
        self.pairs: List[Tuple[socket.socket, socket.socket]] = []
        self.lock = threading.Lock()
        here = os.getcwd()
        os.chdir(os.path.dirname(path))  # bind by a short relative name: the full path may be too long
        try:
            self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            self.sock.bind(os.path.basename(path))
        finally:
            os.chdir(here)
        self.sock.listen(8)
        threading.Thread(target=self._accept, daemon=True).start()

    def _accept(self) -> None:
        while True:
            try:
                c, _ = self.sock.accept()
            except OSError:
                return
            b = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            b.connect(self.backend)
            with self.lock:
                self.pairs.append((c, b))
            for x, y in ((c, b), (b, c)):
                threading.Thread(target=self._pump, args=(x, y), daemon=True).start()

    @staticmethod
    def _pump(src: socket.socket, dst: socket.socket) -> None:
        try:
            while True:
                data = src.recv(65536)
                if not data:
                    break
                dst.sendall(data)
        except OSError:
            pass
        for s in (src, dst):
            try:
                s.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass

    def drop(self) -> None:
        """Close every client connection now."""
        with self.lock:
            pairs, self.pairs = self.pairs, []
        for c, b in pairs:
            for s in (c, b):
                try:
                    s.shutdown(socket.SHUT_RDWR)
                except OSError:
                    pass
                s.close()

    def close(self) -> None:
        self.sock.close()
        self.drop()
        self.server.stop(0)
        shutil.rmtree(self.tmp, ignore_errors=True)


def test_a_read_only_call_is_sent_again_once_and_a_write_raises(sb: Sandbox) -> None:
    fake = FakeServer(sb.socket)
    try:
        with mascc.open(sb.main, auto_start=False, lease_ttl=None) as m:
            assert m.server is not None and m.server.server == "fake/0" and m.server.pid == 1
            t = m.begin(sb.wt("a"))
            ws = t.invalidations()  # the first connection drops; sent again on a new one
            assert list(ws) == [] and ws.as_of == 5
            assert fake.ops.count("invalidations") == 2
            with pytest.raises(mascc.MasccConnectionError) as e:
                t.observe(mascc.ReadObservation("README.md"))
            assert e.value.code == "connection" and "observe" in e.value.message
            assert fake.ops.count("observe") == 1, "a write is not sent again"
            assert m.revision() == 5  # and the next call reconnects
            assert fake.ops.count("begin") == 1, "no new begin after a reconnection"
    finally:
        fake.close()


def test_a_commit_whose_answer_is_lost_is_sent_again_and_answers_the_landing_done(sb: Sandbox) -> None:
    # spec/sdk.md "Landing work twice": a work lands once; a landing asked for again answers the one done.
    fake = FakeServer(sb.socket)
    try:
        with mascc.open(sb.main, auto_start=False, lease_ttl=None) as m:
            t = m.begin(sb.wt("a"))
            r = t.commit(no_defer=True, max_attempts=5)
            assert fake.ops.count("commit") == 2, fake.ops
            assert r.result == "landed" and r.already_landed is not None
            assert (r.already_landed.by, r.already_landed.at, r.already_landed.commit) == ("commit()", 7, "c0ffee")
    finally:
        fake.close()
