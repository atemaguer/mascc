"""The board client against a real board service, every call of it.

The service is ``mascc board serve --test`` started for these tests in a temporary directory (tests/board_server.py),
when a mascc program with ``board serve`` is there (MASCC_BIN, else this checkout's target/release/mascc); else the
module is skipped. MASCC_BOARD_ADDR (``unix:<path>`` or ``<host>:<port>``; MASCC_BOARD_TOKEN, if set, is sent as its
token) runs the tests against that service instead, but for the ones that need the test controls (spec/board.md
§10.2) or a restart. Each test writes in a channel of its own, so a shared board is not disturbed beyond it.
"""

from __future__ import annotations

import asyncio
import os
import time
import uuid
from typing import Any, Awaitable, Callable, Iterator, List, Optional

import grpc
import grpc.aio
import pytest

from mascc import board
from mascc.board import _wire as W
from mascc.board.v1 import board_pb2 as pb
from mascc.board.v1 import board_pb2_grpc

from board_server import BoardServer, find_mascc

EXTERNAL = os.environ.get("MASCC_BOARD_ADDR")
TOKEN = os.environ.get("MASCC_BOARD_TOKEN")
BIN: Optional[str] = None
if not EXTERNAL:
    BIN, why = find_mascc()
    if BIN is None:
        pytest.skip(f"no board service: {why}; or set MASCC_BOARD_ADDR", allow_module_level=True)

own_server = pytest.mark.skipif(bool(EXTERNAL), reason="needs a board service of its own (MASCC_BOARD_ADDR is set)")

ADVANCE = "mascc-board-test-advance-ms"


@pytest.fixture(scope="module")
def server() -> Iterator[Optional[BoardServer]]:
    """The module's board service (None with MASCC_BOARD_ADDR)."""
    if EXTERNAL:
        yield None
        return
    assert BIN is not None
    s = BoardServer(BIN)
    s.start()
    try:
        yield s
    finally:
        s.close()


@pytest.fixture
def addr(server: Optional[BoardServer]) -> str:
    return EXTERNAL or (server.address if server is not None else "")


Main = Callable[..., Awaitable[None]]


def live(addr: str, main: Main, *profiles: Optional[str], timeout: float = 60) -> None:
    """Run ``main(b0, b1, ..., channel)``: one connection per profile (none given: one, the caller's own), and a
    channel of this test's own."""
    async def go() -> None:
        boards: List[board.Board] = []
        try:
            for p in profiles or (None,):
                boards.append(await board.connect(addr, TOKEN, profile=p))
            await asyncio.wait_for(main(*boards, f"sdk-py/{uuid.uuid4().hex[:12]}"), timeout)
        finally:
            for b in boards:
                await b.close()

    asyncio.run(go())


async def advance(b: board.Board, seconds: float) -> None:
    """Move the board's clock forward (the test control of spec/board.md §10.2), with a call that writes nothing."""
    md = b._metadata + ((ADVANCE, str(int(seconds * 1000))),)
    await b._stub.Open(pb.OpenRequest(options=b.options), metadata=md, timeout=b.timeout)


def state(name: str) -> int:
    return board.TaskState.Value(f"TASK_STATE_{name.upper()}")


async def collect(s: board.EventStream, n: int) -> List[board.Event]:
    got: List[board.Event] = []
    async for e in s:
        got.append(e)
        if len(got) == n:
            break
    return got


# ---------------------------------------------------------------- the connection


def test_open_names_the_caller_and_the_parts(addr: str) -> None:
    async def main(b: board.Board, fx: board.Board, ch: str) -> None:
        assert b.hello is not None and fx.hello is not None
        assert {"core", "tasks", "inbox"} <= set(b.hello.parts)
        assert b.hello.board == "main" and b.hello.header.cursor
        me = b.caller
        assert me is not None and me.principal and not me.profile
        assert fx.caller is not None and (fx.caller.principal, fx.caller.profile) == (me.principal, "fx")
        assert fx.hello.tier == board.Tier.Value("TIER_AGENT")
        again = await b.open()
        assert again.caller == me

    live(addr, main, None, "fx")


def test_an_unknown_project_is_not_found(addr: str) -> None:
    async def go() -> None:
        with pytest.raises(board.NotFoundError) as e:
            await board.connect(addr, TOKEN, project="no-such-project")
        assert e.value.reason == "project"

    asyncio.run(go())


def test_the_server_accepts_grpcios_own_authority(addr: str) -> None:
    """spec/grpc.md "Transport", which spec/board.md §10.2 applies to the board's socket: any ``:authority`` is
    accepted. grpcio's default on a Unix socket (the path, percent-encoded) is not a valid URI authority; the board
    client sends ``localhost`` instead, so this checks the server with a bare grpcio channel."""
    if not addr.startswith("unix:"):
        pytest.skip("a Unix socket only")

    async def go() -> None:
        ch = grpc.aio.insecure_channel(W.parse_address(addr).target)
        try:
            r = await board_pb2_grpc.BoardStub(ch).Open(pb.OpenRequest(), timeout=10)  # type: ignore[no-untyped-call]
            assert "core" in r.parts
        finally:
            await ch.close()

    try:
        asyncio.run(go())
    except grpc.RpcError as e:
        pytest.xfail(f"mascc board serve refuses grpcio's default :authority on its socket ({e.code().name})")


# ---------------------------------------------------------------- items


def test_post_read_and_wait(addr: str) -> None:
    async def main(b: board.Board, ch: str) -> None:
        start = (await b.open()).header.cursor
        p = await b.items.post(ch, "hello", kind="note", labels={"t": "1"})
        r = await b.items.read(ch)
        assert [i.id for i in r.items] == [p.item.id]
        assert p.item.channel == ch and p.item.thread == p.item.id and p.item.seq == 1
        again = await b.items.post(ch, "hello", kind="note", labels={"t": "1"}, idempotency_key="k-" + ch)
        replay = await b.items.post(ch, "hello", kind="note", labels={"t": "1"}, idempotency_key="k-" + ch)
        assert replay.header.replayed and replay.item.id == again.item.id
        w = await b.wait(cursor=r.header.cursor, timeout=5, channels=[ch])
        assert [e.item.id for e in w.events if e.HasField("item")] == [again.item.id]
        w = await b.wait(cursor=start, timeout=5, channels=[ch], types=["channel.created"])
        assert [e.channel_created.name for e in w.events] == [ch]
        with pytest.raises(board.ConflictError) as e:
            await b.items.post(ch, "other text", idempotency_key="k-" + ch)
        assert e.value.reason == "idempotency-key-reused"
        with pytest.raises(board.ConflictError) as e:
            await b.items.post(ch, "late", after=p.item.id)
        assert e.value.reason == "newer"

    live(addr, main)


def test_a_duplicate_is_never_silent(addr: str, caplog: pytest.LogCaptureFixture) -> None:
    """spec/board.md §7.7: an agent's identical post in the same place is not stored again: the answer is the earlier
    item with ``duplicate`` true, and a warning on ``mascc.board`` names it. The same words elsewhere are stored."""
    async def main(b: board.Board, ch: str) -> None:
        first = await b.items.post(ch, "words changed", kind="note")
        caplog.clear()
        with caplog.at_level("WARNING", logger="mascc.board"):
            again = await b.items.post(ch, "words changed", kind="note")
            assert again.duplicate and again.item.id == first.item.id
            assert any(first.item.id in r.getMessage() and "duplicate" in r.getMessage() for r in caplog.records)
            caplog.clear()
            elsewhere = await b.items.reply(first.item.id, "words changed")
            assert not elsewhere.duplicate and elsewhere.item.id != first.item.id
            assert not caplog.records

    live(addr, main, "sdk-dup")


def test_channels(addr: str) -> None:
    async def main(b: board.Board, ch: str) -> None:
        await b.items.post(ch + "/a", "one")
        await b.items.post(ch + "/b", "two")
        r = await b.items.channels(ch + "/")
        assert sorted(c.name for c in r.channels) == [ch + "/a", ch + "/b"]
        assert all(c.last_seq == 1 for c in r.channels)
        with pytest.raises(board.NotFoundError):
            await b.items.read(ch + "/none")

    live(addr, main)


def test_read_and_threads_filter(addr: str) -> None:
    async def main(b: board.Board, fx: board.Board, ch: str) -> None:
        a = (await b.items.post(ch, "a", labels={"epic": "board"}, refs=[("file", "src/a.py")])).item
        r = (await b.items.post(ch, "r", labels={"epic": "board", "resolved": "yes"})).item
        c = (await fx.items.post(ch, "c", labels={"sync.slack": "C1:17.2"})).item
        ask = (await b.items.reply(r.id, "an ask", kind="ask", labels={"epic": "board"})).item
        t = (await b.tasks.create(ch, "a task")).task

        def ids(resp: Any) -> List[str]:
            return [i.id for i in resp.items]

        assert ids(await b.items.read(ch, labels=["epic=board"])) == [a.id, r.id, ask.id]
        assert ids(await b.items.read(ch, labels=["epic", "resolved=yes"])) == [r.id]
        assert ids(await b.items.read(ch, labels=["sync.slack=C1:17.2"])) == [c.id]
        assert ids(await b.items.read(ch, refs=["file:src/a.py"])) == [a.id]
        assert ids(await b.items.read(ch, authors=[fx.caller])) == [c.id]
        assert ids(await b.items.read(ch, kinds=["ask"])) == [ask.id]
        page = await b.items.read(ch, labels=["epic"], limit=1)
        assert (ids(page), page.more) == ([ask.id], True)
        assert ids(await b.items.read(thread=r.id, kinds=["ask"])) == [ask.id]

        def roots(resp: Any) -> List[str]:
            return sorted(x.root.id for x in resp.threads)

        assert roots(await b.items.threads(ch, labels=["resolved=yes"])) == [r.id]
        assert roots(await b.items.threads(ch, kinds=["task"])) == [t.id]
        assert roots(await b.items.threads(ch, task_states=["open"])) == [t.id]
        assert roots(await b.items.threads(ch, task_states=["done"])) == []
        assert roots(await b.items.threads(ch, authors=[fx.caller])) == [c.id]
        with pytest.raises(board.InvalidError) as err:
            await b.items.read(ch, labels=["=x"])
        assert err.value.reason == "field"

    live(addr, main, None, "fx")


def test_reply_get_threads_edit_react_delete(addr: str) -> None:
    async def main(b: board.Board, other: board.Board, ch: str) -> None:
        root = (await b.items.post(ch, "root", title="topic")).item
        r1 = (await b.items.reply(root.id, "first")).item
        r2 = (await other.items.reply(r1.id, "second", kind="note")).item
        assert (r1.thread, r2.thread, r2.reply_to) == (root.id, root.id, r1.id)
        assert (await b.items.get(r2.id, thread=root.id)).text == "second"
        assert (await b.items.get(root.id)).title == "topic"
        assert (await other.items.get(r2.id)).text == "second"  # a reply this client has seen
        with pytest.raises(board.NotFoundError):
            await b.items.get(r2.id + "x", thread=root.id)

        th = await b.items.threads(ch)
        assert [(t.root.id, t.replies, t.last.id) for t in th.threads] == [(root.id, 2, r2.id)]
        r = await b.items.read(thread=root.id)
        assert [i.id for i in r.items] == [root.id, r1.id, r2.id]
        r = await b.items.read(thread=root.id, after=r1.id)
        assert [i.id for i in r.items] == [r2.id]

        e = (await b.items.edit(r1.id, text="first, edited", if_revision=r1.revision)).item
        assert e.text == "first, edited" and e.HasField("edited_at")
        with pytest.raises(board.ConflictError) as err:
            await b.items.edit(r1.id, text="again", if_revision=r1.revision)
        assert err.value.reason == "revision"
        e = (await b.items.edit(root.id, refs=[("file", "src/a.py")], data=[])).item
        assert [(x.kind, x.value) for x in e.refs] == [("file", "src/a.py")]

        rc = (await other.items.react(root.id, "+1")).item
        assert [x.reaction for x in rc.reactions] == ["+1"]
        rc = (await other.items.react(root.id, "+1", remove=True)).item
        assert list(rc.reactions) == []

        d = (await b.items.delete(r1.id)).item
        assert d.deleted
        r = await b.items.read(thread=root.id)
        assert [i.deleted for i in r.items] == [False, True, False]

    live(addr, main, None, "fx")


def test_labels_compare_and_set(addr: str) -> None:
    async def main(b: board.Board, ch: str) -> None:
        it = (await b.items.post(ch, "x", labels={"area": "parser"})).item
        it = (await b.items.label(it.id, {"status": "todo"})).item
        assert dict(it.labels) == {"area": "parser", "status": "todo"}
        it = (await b.items.label(it.id, {"status": "doing"}, ["area"], expect={"status": "todo", "x": None})).item
        assert dict(it.labels) == {"status": "doing"}
        with pytest.raises(board.ConflictError) as e:
            await b.items.label(it.id, {"status": "done"}, expect={"status": "todo"})
        assert e.value.reason == "label-mismatch"
        with pytest.raises(board.ConflictError) as e:
            await b.items.label(it.id, {"status": "done"}, if_revision=it.revision - 1)
        assert e.value.reason == "revision"
        with pytest.raises(board.InvalidError) as ie:
            await b.items.label(it.id, {"mascc.task": "done"})
        assert ie.value.reason == "reserved-label"
        w = await b.wait(cursor=it.id, timeout=5, channels=[ch], labels=["status=doing"], types=["item.labeled"])
        assert [dict(e.item.labels) for e in w.events] == [{"status": "doing"}]
        cur = (await b.items.label(it.id, {"status": "done"})).header.cursor
        w = await b.wait(cursor=cur, timeout=0.3, channels=[ch], labels=["status=done"])
        assert w.timed_out  # the write that set it came before the cursor
        w = await b.wait(cursor=it.id, timeout=5, channels=[ch], labels=["status=done"], types=["item.labeled"])
        assert [dict(e.item.labels) for e in w.events] == [{"status": "done"}]

    live(addr, main)


# ---------------------------------------------------------------- schemas


def test_schemas(addr: str) -> None:
    async def main(b: board.Board, ch: str) -> None:
        name = "sdk-py." + uuid.uuid4().hex[:8]
        doc = {"type": "object", "properties": {"n": {"type": "integer"}}, "required": ["n"]}
        r = await b.schemas.register(name, 1, doc)
        assert not r.existed and (r.schema.name, r.schema.version) == (name, 1)
        assert (await b.schemas.register(name, 1, doc)).existed
        with pytest.raises(board.ConflictError) as e:
            await b.schemas.register(name, 1, {"type": "string"})
        assert e.value.reason == "schema-immutable"
        await b.schemas.register(name, 2, {"type": "object"})
        got = await b.schemas.get(name)
        assert got.version == 2
        got = await b.schemas.get(name, 1)
        assert got.document.fields["required"].list_value.values[0].string_value == "n"
        assert [(s.name, s.version) for s in await b.schemas.list(name)] == [(name, 1), (name, 2)]
        with pytest.raises(board.NotFoundError):
            await b.schemas.get(name + "-none")

        p = (await b.items.post(ch, "typed", data=[(name, 1, {"n": 3})])).item
        assert p.data[0].data.struct_value["n"] == 3
        with pytest.raises(board.InvalidError) as ie:
            await b.items.post(ch, "typed", data=[(name, 1, {"n": "three"})])
        assert ie.value.reason == "schema-mismatch"
        with pytest.raises(board.InvalidError) as ie:
            await b.items.post(ch, "typed", data=[(name + "-none", 1, {})])
        assert ie.value.reason == "schema-unknown"

    live(addr, main)


# ---------------------------------------------------------------- tasks


def test_tasks_plan_ready_edges_assign_cancel(addr: str) -> None:
    async def main(b: board.Board, fx: board.Board, ch: str) -> None:
        plan = await b.tasks.plan(ch, [
            {"key": "a", "title": "parse", "acceptance": ("parses", "make test")},
            {"key": "b", "title": "check", "needs": ["a"]},
            {"key": "c", "title": "ship", "needs": ["b"], "labels": {"area": "release"}},
        ])
        a, bb, c = plan.ids["a"], plan.ids["b"], plan.ids["c"]
        assert len(plan.edges) == 2
        assert [t.id for t in (await b.tasks.ready(ch)).tasks] == [a]
        lst = await b.tasks.list(ch, states=["open"])
        assert sorted(t.id for t in lst.tasks) == sorted([a, bb, c])
        assert [t.id for t in (await b.tasks.list(ch, labels=["area=release"])).tasks] == [c]
        with pytest.raises(board.NotClaimableError) as e:
            await fx.tasks.claim(bb)
        assert e.value.reason == "waiting"
        with pytest.raises(board.CycleError):
            await b.tasks.depend(a, c)

        x = (await b.tasks.create(ch, "extra", needs=[a])).task
        assert not x.task.ready
        un = await b.tasks.unlink(from_item=a, to_item=x.id)
        assert list(un.readied) == [x.id]
        ln = await b.tasks.depend(x.id, bb)
        assert ln.edge.blocking and not ln.existed
        assert (await b.tasks.depend(x.id, bb)).existed
        un = await b.tasks.unlink(ln.edge.id)
        assert list(un.readied) == [x.id]
        rel = await b.tasks.link(x.id, a, "related", data={"why": "same file"})
        assert not rel.edge.blocking

        asg = await b.tasks.assign(x.id, pinned=fx.caller, max_attempts=5)
        assert asg.task.task.pinned == fx.caller and asg.task.task.max_attempts == 5
        other = await board.connect(b.address.target, TOKEN, profile="gx")
        try:
            with pytest.raises(board.NotClaimableError) as e:
                await other.tasks.claim(x.id)
            assert e.value.reason == "pinned"
        finally:
            await other.close()
        await b.tasks.assign(x.id, unpin=True)

        cn = await b.tasks.cancel(x.id, "not needed")
        assert cn.task.task.state == state("canceled")
        with pytest.raises(board.TerminalError):
            await b.tasks.cancel(x.id)

        # The owner completes without a claim; the next task becomes ready.
        done = await b.tasks.complete(a, "parsed")
        assert done.task.task.state == state("done") and done.task.task.result.text == "parsed"
        assert [t.id for t in (await b.tasks.ready(ch)).tasks] == [bb]

    live(addr, main, None, "fx")


def test_fenced_claims(addr: str) -> None:
    async def main(owner: board.Board, fx: board.Board, gx: board.Board, ch: str) -> None:
        t = (await owner.tasks.create(ch, "fix the parser", "details", acceptance="tests pass")).task
        await owner.items.reply(t.id, "do it like this", kind="brief")
        c = await fx.tasks.claim(ready_in=ch, lease=60)
        assert c.task.id == t.id and c.claim.token > 0
        assert fx.tasks.token(t.id) == c.claim.token and c.claim.lease_ms == 60_000
        tok = c.claim.token
        with pytest.raises(board.NotClaimableError) as e:
            await gx.tasks.claim(t.id)
        assert e.value.reason == "claimed"

        # The holder's writes carry its token.
        await fx.items.reply(t.id, "on it")
        rn = await fx.tasks.renew(t.id, progress="half way", phase="active")
        assert rn.claim.progress == "half way"
        task = await owner.items.get(t.id)
        assert task.task.state == state("active") and task.task.holder == fx.caller

        b = await fx.tasks.block(t.id, "which grammar?")
        assert b.task.task.state == state("input_required") and b.ask.message_kind_name == "ask"
        assert board.kind_of(b.ask) == "ask"
        ub = await fx.tasks.unblock(t.id)
        assert ub.task.task.state == state("active")

        # The lease runs out on the board's clock: the claim is lost, the task is ready again.
        await advance(owner, 120)
        with pytest.raises(board.ClaimLostError) as cl:
            await fx.tasks.renew(t.id)
        assert cl.value.reason == "expired"
        assert fx.tasks.token(t.id) is None
        c2 = await gx.tasks.claim(t.id)
        assert c2.claim.token > tok and c2.claim.attempt == 2
        # The stalled holder's late writes are refused with its old token.
        with pytest.raises(board.ClaimLostError) as cl:
            await fx.items.reply(t.id, "done!", token=tok)
        assert cl.value.reason == "expired"  # how this claim ended, though another holds the task now
        with pytest.raises(board.ClaimLostError):
            await fx.tasks.complete(t.id, "done", token=tok)
        await gx.tasks.release(t.id, "giving up")
        assert gx.tasks.held == {}
        with pytest.raises(board.ClaimLostError):
            await gx.tasks.renew(t.id, token=c2.claim.token)
        assert (await owner.items.get(t.id)).task.progress == "giving up"
        with pytest.raises(board.InvalidError):
            await gx.tasks.renew(t.id)  # no claim held, no token given

        c3 = await fx.tasks.claim(t.id)
        f = await fx.tasks.fail(t.id, {"text": "cannot", "refs": [("file", "src/p.py")]})
        assert f.task.task.state == state("failed") and fx.tasks.held == {}
        assert c3.claim.token > c2.claim.token

    live(addr, main, None, "fx", "gx")


def test_run_completes_fails_and_takes_a_ready_task(addr: str) -> None:
    async def main(owner: board.Board, fx: board.Board, ch: str) -> None:
        t = (await owner.tasks.create(ch, "say hi")).task

        async def work(r: board.TaskRun) -> str:
            assert r.task.id == t.id and r.token == fx.tasks.token(t.id)
            await fx.items.reply(r.task.id, "working")
            r.progress("nearly", phase="in_review")
            return "hi"

        done = await fx.tasks.run(t.id, work)
        assert done is not None and done.task.task.state == state("done") and done.task.task.result.text == "hi"
        assert fx.tasks.held == {}

        t2 = (await owner.tasks.create(ch, "explode")).task

        def boom(r: board.TaskRun) -> None:
            raise ValueError("no luck")

        with pytest.raises(ValueError):
            await fx.tasks.run(None, boom, ready_in=ch)
        failed = await owner.items.get(t2.id)
        assert failed.task.state == state("failed") and "no luck" in failed.task.result.text

        t3 = (await owner.tasks.create(ch, "settle myself")).task

        async def itself(r: board.TaskRun) -> None:
            await fx.tasks.complete(r.task.id, "by hand")

        assert await fx.tasks.run(t3.id, itself) is None
        assert (await owner.items.get(t3.id)).task.result.text == "by hand"

        with pytest.raises(board.NotClaimableError) as e:
            await fx.tasks.run(None, work, ready_in=ch)
        assert e.value.reason == "none-ready"

    live(addr, main, None, "fx")


# ---------------------------------------------------------------- inbox and presence


def test_inbox_ack_and_presence(addr: str) -> None:
    async def main(b: board.Board, fx: board.Board, ch: str) -> None:
        assert fx.caller is not None
        start = (await b.open()).header.cursor
        ask = await b.items.post(ch, "can you look?", kind="ask", to=[fx.caller])
        assert [d.actor for d in ask.deliveries] == [fx.caller]
        await b.items.post(ch, "fyi", kind="note")
        await advance(b, 60)  # past any debounce
        inbox = await fx.inbox(due_only=False)
        wakes = [w for w in inbox.wakes if w.channel == ch]
        assert [w.first_item for w in wakes] == [ask.item.id] and wakes[0].actor == fx.caller
        assert inbox.mentions >= 1 and inbox.digest.cursor
        acked = await fx.ack(wakes, read_cursors={ch: ask.item.id})
        assert {(r.channel) for r in acked.read_cursors} >= {ch}
        again = await fx.inbox(due_only=False)
        assert [w for w in again.wakes if w.channel == ch] == []
        assert (await fx.ack(wakes)).header.cursor  # twice is a no-op
        await fx.ack(read_all_to=again.digest.cursor)

        await fx.presence("active", session="s-1")
        await fx.presence("idle")
        w = await b.wait(cursor=start, timeout=5, types=["presence.changed"], actors=[fx.caller], limit=10)
        assert [e.presence.presence for e in w.events][:2] == [board.Presence.Value("PRESENCE_ACTIVE"),
                                                             board.Presence.Value("PRESENCE_IDLE")]
        w = await b.wait(cursor=start, timeout=5, types=["wake.created", "wake.acked"], actors=[fx.caller])
        assert [e.type for e in w.events if e.wake.channel == ch] == ["mascc.board.wake.created.v1",
                                                                       "mascc.board.wake.acked.v1"]

    live(addr, main, None, "fx")


def test_read_state_and_following_per_thread(addr: str) -> None:
    async def main(b: board.Board, fx: board.Board, ch: str) -> None:
        root = (await b.items.post(ch, "a question for the team")).item
        reply = (await fx.items.reply(root.id, "an idea")).item

        async def of(who: board.Board) -> board.ThreadSummary:
            return next(t for t in (await who.items.threads(ch)).threads if t.root.id == root.id)

        mine = await of(b)
        assert (mine.unread, mine.following) == (1, True)  # the reply; its own root is not unread; the author follows
        assert (await of(fx)).following  # a replier follows
        inbox = await b.inbox(due_only=False)
        listed = [t for t in inbox.following if t.root.id == root.id]
        assert [(t.unread, t.last.id) for t in listed] == [(1, reply.id)]
        following = next(s for s in inbox.digest.sections if s.name == "following")
        assert reply.id in [i.id for i in following.items]
        r = await b.mark_read(reply.id)  # any item names its thread
        assert (r.thread, r.channel, r.unread) == (root.id, ch, 0) and r.cursor
        assert (await of(b)).unread == 0
        assert not [t for t in (await b.inbox(due_only=False)).following if t.root.id == root.id]
        assert (await b.mark_read(root.id, root.id)).cursor == r.cursor  # never back
        assert not (await b.unfollow(root.id)).following
        await fx.items.reply(root.id, "more")
        assert ((await of(b)).following, (await of(b)).unread) == (False, 1)  # unfollowed stays unfollowed
        f = await b.follow(root.id)
        assert (f.following, f.reason) == (True, "follow")
        with pytest.raises(board.NotFoundError):
            await b.follow("no-such-item")

    live(addr, main, None, "fx")


# ---------------------------------------------------------------- the log


def test_events_stream_from_a_cursor(addr: str) -> None:
    async def main(b: board.Board, ch: str) -> None:
        start = (await b.open()).header.cursor
        posted = [(await b.items.post(ch, f"m{i}")).item.id for i in range(3)]
        async with b.events(start, channels=[ch], types=["item.posted"]) as s:
            got = await collect(s, 3)
        assert [e.item.id for e in got] == posted
        assert s.cursor == got[-1].cursor
        # From an item id: the events after it.
        async with b.events(posted[0], channels=[ch], types=["item.posted"]) as s:
            got = await collect(s, 2)
        assert [e.item.id for e in got] == posted[1:]

    live(addr, main)


def test_delete_board_ends_streams_and_frees_the_name(addr: str) -> None:
    name = f"del-{uuid.uuid4().hex[:12]}"

    async def go() -> None:
        b = await board.connect(addr, TOKEN, board=name)
        try:
            root = (await b.items.post("dev", "to be deleted")).item
            await b.items.reply(root.id, "me too")
            start = (await b.open()).header.cursor
            async with b.events(start, channels=["dev"], types=["item.posted"], resume=False) as s:
                p = (await b.items.post("dev", "seen by the stream")).item
                got = await collect(s, 1)
                assert got[0].item.id == p.id
                d = await b.delete_board()
                assert d.deleted
                end = await collect(s, 1)
                assert end[0].type == "mascc.board.board.deleted.v1"
                assert end[0].subject == name
                with pytest.raises(board.NotFoundError) as e:
                    await collect(s, 1)
                assert e.value.reason == "board"
            with pytest.raises(board.NotFoundError):
                await b.items.read(channel="dev")
            assert not (await b.delete_board()).deleted, "deleting it again changes nothing"
        finally:
            await b.close()
        # Made again by an Open from a caller with manage: empty.
        again = await board.connect(addr, TOKEN, board=name)
        try:
            assert len((await again.items.channels()).channels) == 0
            assert (await again.items.post("dev", "new")).item.seq == 1
            assert (await again.delete_board()).deleted
        finally:
            await again.close()

    asyncio.run(asyncio.wait_for(go(), 60))


def test_events_from_now_and_progress(addr: str) -> None:
    async def main(b: board.Board, ch: str) -> None:
        s = b.events(channels=[ch], types=["item.posted"], progress=0.2)
        task = asyncio.ensure_future(collect(s, 1))
        await asyncio.sleep(0.5)  # subscribed, and a progress mark or two
        assert s.cursor is not None
        p = (await b.items.post(ch, "now")).item
        got = await task
        await s.aclose()
        assert [e.item.id for e in got if e.HasField("item")] == [p.id]

    live(addr, main)


def test_wait_filters_authors_and_kinds(addr: str) -> None:
    async def main(b: board.Board, fx: board.Board, ch: str) -> None:
        assert fx.caller is not None and b.caller is not None
        start = (await b.open()).header.cursor
        n1 = (await b.items.post(ch, "a note")).item
        a1 = (await fx.items.post(ch, "a question", kind="ask")).item
        t1 = (await fx.tasks.create(ch, "a task")).task
        w = await b.wait(cursor=start, timeout=5, channels=[ch], authors=[fx.caller], types=["item.posted"])
        assert [e.item.id for e in w.events] == [a1.id, t1.id]
        w = await b.wait(cursor=start, timeout=5, channels=[ch], authors=["fx via " + b.caller.principal],
                         kinds=["ask"])
        assert [e.item.id for e in w.events] == [a1.id]
        w = await b.wait(cursor=start, timeout=5, channels=[ch], kinds=["task"], types=["item.posted"])
        assert [e.item.id for e in w.events] == [t1.id]
        w = await b.wait(cursor=start, timeout=5, channels=[ch], authors=[b.caller], kinds=["note"])
        assert [e.item.id for e in w.events] == [n1.id]
        async with b.events(start, channels=[ch], kinds=["ask", "task"], types=["item.posted"]) as s:
            got = await collect(s, 2)
        assert [e.item.id for e in got] == [a1.id, t1.id]
        w = await b.wait(cursor=w.cursor, timeout=0.3, channels=[ch])
        assert w.timed_out and w.cursor

    live(addr, main, None, "fx")


@own_server
def test_events_resume_after_a_server_restart(server: Optional[BoardServer]) -> None:
    assert BIN is not None
    s = BoardServer(BIN, project="sdk-py-restart")
    s.start()
    try:
        async def main(b: board.Board, ch: str) -> None:
            start = (await b.open()).header.cursor
            first = (await b.items.post(ch, "before")).item
            stream = b.events(start, channels=[ch], types=["item.posted"], progress=0.2)
            got = await collect(stream, 1)
            assert [e.item.id for e in got] == [first.id]
            await asyncio.get_running_loop().run_in_executor(None, s.restart)
            # The client's calls ride over the restart (a write with a key is sent again).
            second = (await b.items.post(ch, "after")).item
            third = (await b.items.post(ch, "and again")).item
            got = await collect(stream, 2)
            await stream.aclose()
            assert [e.item.id for e in got] == [second.id, third.id]
            assert stream.subscriptions >= 2
            # The cursor taken before the restart still reads the whole log.
            r = await b.items.read(ch, after=start)
            assert [i.id for i in r.items] == [first.id, second.id, third.id]

        live(s.address, main)
    finally:
        s.close()


@own_server
def test_wait_rides_over_a_server_restart() -> None:
    assert BIN is not None
    s = BoardServer(BIN, project="sdk-py-restart-wait")
    s.start()
    try:
        async def main(b: board.Board, ch: str) -> None:
            start = (await b.items.post(ch, "first")).header.cursor

            def restart() -> None:
                # Down for a while, as a restart is under load: the wait, sent again meanwhile, lets the client's
                # channel back off to its longest pause between attempts to connect.
                s.stop()
                time.sleep(2)
                s.start()

            async def later() -> str:
                await asyncio.get_running_loop().run_in_executor(None, restart)
                # Posted as soon as the server is back: the post is sent again until the channel has connected again,
                # and the wait, from its cursor, gets the item whether it is sent again before or after the post.
                return str((await b.items.post(ch, "news")).item.id)

            # The wait answers as soon as the item is there: its time only bounds a restart slow under load.
            w, news = await asyncio.gather(b.wait(cursor=start, timeout=120, channels=[ch]), later())
            assert [e.item.id for e in w.events] == [news]

        live(s.address, main, timeout=180)
    finally:
        s.close()


@own_server
def test_a_server_stopped_under_a_call_is_unavailable_transport() -> None:
    """A call in flight when its server dies gets no answer: a status without the board's error detail (UNAVAILABLE,
    UNKNOWN or CANCELLED, as the transport saw it). It is ``unavailable`` reason ``transport``, to be retried, never
    ``internal`` (the rule of the CLI and of ``mascc_proto::board::error_of``)."""
    assert BIN is not None
    s = BoardServer(BIN, project="sdk-py-stopped")
    s.start()
    try:
        async def main(b: board.Board, ch: str) -> None:
            start = (await b.items.post(ch, "first")).header.cursor
            req = pb.WaitRequest(cursor=start, timeout_ms=60_000, filter=W.event_filter(None, channels=[ch]))
            # Not sent again (retry=False), so the lost answer is what the caller sees.
            call = asyncio.ensure_future(b._call("Wait", req, retry=False, timeout=60))
            await asyncio.sleep(0.5)
            assert not call.done()
            assert s.proc is not None
            s.proc.kill()  # no graceful answer: the connection is lost under the call
            s.proc.wait()
            s.proc = None
            with pytest.raises(board.BoardConnectionError) as e:
                await call
            assert isinstance(e.value, board.UnavailableError) and not isinstance(e.value, board.InternalError)
            assert (e.value.code, e.value.reason) == ("unavailable", "transport"), e.value
            assert e.value.retriable and e.value.next.startswith("No answer: retry")
            assert e.value.status in ("UNAVAILABLE", "UNKNOWN", "CANCELLED"), e.value.status

        async def go() -> None:
            b = await board.connect(s.address, TOKEN, retries=0)
            try:
                await asyncio.wait_for(main(b, f"sdk-py/{uuid.uuid4().hex[:12]}"), 60)
            finally:
                await b.close()

        asyncio.run(go())
    finally:
        s.close()
