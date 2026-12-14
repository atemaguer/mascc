"""What mascc.v1 (spec/grpc.md, "What is new in mascc.v1") made simpler in the client: a handle is valid on any
connection and after a server restart (no new Begin), the options are checked by Open (no other call in open),
only work renews a session's lease, "not enabled" and "another server" are machine-readable, a watch says where it
starts; and the shared rules: close() revokes the leases it granted, the long socket path."""

from __future__ import annotations

import os
import signal
import time
from typing import Any, List, Optional

import pytest

import mascc
import mascc.client as C
from conftest import Sandbox
from helpers import edit_foo, read_app, wait_for
from mascc._discovery import mascc_command, spawn_server


@pytest.fixture
def ops(monkeypatch: pytest.MonkeyPatch) -> List[str]:
    """The calls the sync client makes, in order."""
    seen: List[str] = []
    orig = C._Connection.call

    def call(self: Any, op: str, req: Any, timeout: Optional[float] = None) -> Any:
        seen.append(op)
        return orig(self, op, req, timeout)

    monkeypatch.setattr(C._Connection, "call", call)
    return seen


def test_open_makes_one_call_and_it_checks_the_options(sb: Sandbox, ops: List[str]) -> None:
    with mascc.open(sb.main, policy={"warn": {"max_per_delivery": 3}}) as m:
        assert set(ops) == {"open"}, "the policy is checked by Open: no extra Begin"
        assert m.server is not None and m.server.version
    ops.clear()
    with pytest.raises(mascc.PolicyError) as e:
        mascc.open(sb.main, policy={"warn": {"relevance": "vibes"}})
    assert set(ops) == {"open"} and "relevance" in e.value.message


def test_a_handle_is_valid_after_a_server_restart_without_a_new_begin(sb: Sandbox, ops: List[str]) -> None:
    p = sb.serve()
    with mascc.open(sb.main, auto_start=False, lease_ttl=None) as m:
        a = m.begin(sb.wt("a"), agent="alice", session="s-alice")
        b = m.begin(sb.wt("b"), agent="bob", session="s-bob")
        b.observe(read_app(sb))
        p.send_signal(signal.SIGKILL)
        p.wait(10)
        p2 = sb.serve()
        try:
            a.observe(edit_foo(sb))  # sent on a new connection, to the new server, as it was
            ws = b.invalidations(digest=True)  # b only read it: a stale read is in the digest
            assert [w.path for w in ws] == ["src/app.py"] and ws[0].from_.agent == "alice"
            assert m.server is not None and m.server.pid == p2.pid
            assert ops.count("begin") == 2 and ops.count("open") == 2, ops
        finally:
            p2.terminate()
            p2.wait(10)


def test_only_work_renews_a_sessions_lease(sb: Sandbox) -> None:
    with mascc.open(sb.main, lease_ttl=None) as m:
        a = m.begin(sb.wt("a"), session="s-alice")
        a.observe(read_app(sb, "a"))
        # Calls that only look, for two and a half TTLs: the lease expires.
        g = m.lease_grant("s-alice", ttl=1.0)
        end = time.monotonic() + 2.5
        while time.monotonic() < end:
            a.invalidations()
            a.lease()
            a.validate()
            time.sleep(0.05)
        with pytest.raises(mascc.MasccError) as e:
            m.lease_keepalive(g.lease)
        assert e.value.code == mascc.ErrorCode.LEASE_EXPIRED
        # Work, for as long: it renews the lease at each call.
        g2 = m.lease_grant("s-alice", ttl=1.0)
        end = time.monotonic() + 2.5
        while time.monotonic() < end:
            a.observe(read_app(sb, "a"))
            time.sleep(0.05)
        assert m.lease_keepalive(g2.lease).lease == g2.lease


def test_another_server_and_not_enabled_are_exit_codes(sb: Sandbox, env: Any, bin: str) -> None:
    p = sb.serve()
    try:
        s = spawn_server(mascc_command(bin), str(sb.main))
        try:
            s.proc.wait(30)
            assert s.another_serves(), (s.exited(), s.stderr())
        finally:
            s.release()
    finally:
        p.terminate()
        p.wait(10)
    os.mkdir(env / "off")
    off = Sandbox(env / "off", bin, setup=False)
    s = spawn_server(mascc_command(bin), str(off.main))
    try:
        s.proc.wait(30)
        err = s.failure("the socket")
        assert err.code == mascc.ErrorCode.NOT_ENABLED and not s.another_serves(), (s.exited(), s.stderr())
    finally:
        s.release()
    with pytest.raises(mascc.MasccError) as e:
        mascc.open(off.main, create=False)
    assert e.value.code == mascc.ErrorCode.NOT_ENABLED


def test_a_watch_starts_at_the_stores_revision_when_it_is_asked(sb: Sandbox) -> None:
    with mascc.open(sb.main, lease_ttl=None) as m:
        a = m.begin(sb.wt("a"), session="s-alice")
        a.observe(read_app(sb, "a"))
        r = m.revision()
        events: List[mascc.WatchEvent] = []
        m.on_event(events.append)
        assert m._cursor == r, "created.from is the store's revision when the watch was asked"
        a.observe(edit_foo(sb))
        a.abort()
        wait_for(lambda: any(e.event == "abort" for e in events), what="the abort event")
        assert events and all(e.revision > r for e in events)


def test_close_revokes_the_leases_it_granted(sb: Sandbox) -> None:
    m = mascc.open(sb.main)
    a = m.begin(sb.wt("a"), session="s-alice")
    a.observe(edit_foo(sb))
    mine = m.lease_grant("s-mine", ttl=60)  # granted by the caller: not revoked by close
    pid = m.server.pid  # type: ignore[union-attr]
    tmp = m._address._tmp
    m.close()
    if tmp is not None:
        assert not os.path.exists(tmp), "the short link to a long socket path is removed"
    with mascc.open(sb.main, auto_start=False, lease_ttl=None) as m2:
        assert m2.server is not None and m2.server.pid == pid
        assert [(l.session, l.lease) for l in m2.status().leases] == [("s-mine", mine.lease)]
        lease = m2.begin(sb.wt("a"), session="s-alice").lease()
        assert lease is not None and lease.state == "expired", "its transaction expired at once (still open)"


def test_async_open_makes_one_call_and_close_revokes(sb: Sandbox) -> None:
    import asyncio

    from mascc.aio import open_async

    async def main() -> None:
        m = await open_async(sb.main, policy={"warn": {"max_per_delivery": 3}})
        a = await m.begin(sb.wt("a"), session="s-alice")
        await a.observe(edit_foo(sb))
        assert [l.session for l in (await m.status()).leases] == ["s-alice"]
        await m.close()
        async with await open_async(sb.main, auto_start=False, lease_ttl=None) as m2:
            assert (await m2.status()).leases == []
        with pytest.raises(mascc.PolicyError):
            await open_async(sb.main, policy={"warn": {"relevance": "vibes"}})

    asyncio.run(main())
