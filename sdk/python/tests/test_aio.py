"""The asyncio API against a real `mascc serve`."""

from __future__ import annotations

import asyncio
import os
import signal
from typing import List

import pytest

import mascc
from conftest import Sandbox, git
from helpers import STALE_READS_INTERRUPT, commit_all, edit_foo, read_app
from mascc.aio import AsyncTransaction, open_async


async def until(cond, timeout: float = 10.0) -> None:  # type: ignore[no-untyped-def]
    loop = asyncio.get_running_loop()
    end = loop.time() + timeout
    while not cond():
        assert loop.time() < end, "timed out"
        await asyncio.sleep(0.02)


def test_async_two_agents_push_commit_and_conflict(sb: Sandbox) -> None:
    async def main() -> None:
        async with await open_async(sb.main, policy=STALE_READS_INTERRUPT) as m:
            a = await m.begin(sb.wt("a"), agent="alice", session="s-alice")
            b = await m.begin(sb.wt("b"), agent="bob", session="s-bob")
            await b.observe(read_app(sb))
            got: List[mascc.Warning] = []
            txns: List[AsyncTransaction] = []

            async def on_inv(w: mascc.Warning, t: AsyncTransaction) -> None:
                got.append(w)
                txns.append(t)

            await m.on_invalidate(on_inv)
            events: List[mascc.WatchEvent] = []
            await m.on_event(events.append)
            await a.observe(edit_foo(sb, "def foo(a, b=0):"))
            await until(lambda: bool(got))
            assert got[0].path == "src/app.py" and txns[0] is b
            assert list(await b.invalidations()) == []
            u = await b.read("src/app.py")
            assert u.peers and u.peers[0].work.workspace == str(sb.wt("a"))
            commit_all(sb.wt("a"), "foo")
            assert all(f.level != "error" for f in await a.validate())
            p = await a.prepare()
            assert p.prepared and p.revision
            sb.write(sb.main, "README.md", "moved\n")
            commit_all(sb.main, "move")
            with pytest.raises(mascc.ConflictError) as e:
                await a.commit(expect={"target_tip": p.base, "revision": p.revision})
            assert e.value.target_tip == git(sb.main, "rev-parse", "main")
            r = await a.commit()
            assert r.result == "landed"
            assert isinstance(await b.sync(), (mascc.SyncMerged, mascc.SyncSkipped))
            await b.observe(mascc.ReadObservation("README.md"))
            ab = await b.abort(reason="done")
            assert ab.txn_id == b.id
            st = await m.status()
            assert sorted(l.session for l in st.leases) == ["s-alice", "s-bob"]
            assert await m.revision() > 0
            assert await a.lease() is None  # landed: no open transaction in wt-a
        with pytest.raises(mascc.MasccError) as e2:
            await m.revision()
        assert e2.value.code == "closed"

    asyncio.run(main())


def test_async_reconnects_after_the_server_is_killed(sb: Sandbox) -> None:
    async def main() -> None:
        m = await open_async(sb.main, policy=STALE_READS_INTERRUPT)
        try:
            a = await m.begin(sb.wt("a"), session="s-alice")
            b = await m.begin(sb.wt("b"), session="s-bob")
            await b.observe(read_app(sb))
            got: List[mascc.Warning] = []
            await m.on_invalidate(lambda w, t: got.append(w))
            old = m.server.pid  # type: ignore[union-attr]
            os.kill(old, signal.SIGKILL)
            await until(lambda: m.server is not None and m.server.pid != old)
            await a.observe(edit_foo(sb))
            await until(lambda: bool(got))
            assert sorted(l.session for l in (await m.status()).leases) == ["s-alice", "s-bob"]
        finally:
            await m.close()

    asyncio.run(main())


def test_async_workspaces(sb: Sandbox) -> None:
    async def main() -> None:
        async with await open_async(sb.main) as m:
            ws = await m.workspaces.register("git-worktree", str(sb.wt("a")))
            assert mascc.is_workspace_id(ws.id) and ws.locator == str(sb.wt("a"))
            assert ws in await m.workspaces.list()
            with pytest.raises(mascc.MasccError) as e:
                await m.workspaces.register("sandbox", "box-7")
            assert e.value.code == "unsupported"
            with pytest.raises(mascc.MasccError) as e:
                await m.workspaces.register("clone", "/somewhere")
            assert e.value.code == "not-a-workspace", "not a clone"
            for where in (ws, ws.id, sb.wt("a")):
                t = await m.begin(where)
                assert t.workspace_id == ws.id

    asyncio.run(main())


def test_async_errors(sb: Sandbox, env: object) -> None:
    async def main() -> None:
        with pytest.raises(mascc.MasccConnectionError):
            await open_async(sb.main, auto_start=False)
        with pytest.raises(mascc.PolicyError):
            await open_async(sb.main, policy={"warn": {"max_per_delivery": "lots"}})
        async with await open_async(sb.main) as m:
            with pytest.raises(mascc.MasccError) as e:
                await m.begin("/")
            assert e.value.code == "not-a-workspace"
            t = await m.begin(sb.wt("a"))
            with pytest.raises(mascc.MasccError) as e:
                await t.commit()
            assert e.value.code == "no-transaction"

    asyncio.run(main())
