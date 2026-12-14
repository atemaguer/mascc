"""The board client (mascc.board) against a fake service in this process (board_fake.py): the client's own logic,
not the board's. Options and token on every call, idempotency keys and retries, fencing tokens attached to the
claimant's writes, the renewal timer of ``tasks.run``, the event stream's resumption, ``wait``, and the errors."""

from __future__ import annotations

import asyncio
import os
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path
from typing import Any, Awaitable, Callable, List

import pytest

from board_fake import FakeBoard, board_error, serve
from mascc import board
from mascc.board.v1 import board_pb2 as pb

SRC = Path(__file__).resolve().parents[1] / "src"


def run(main: Callable[[FakeBoard, str], Awaitable[None]], fake: FakeBoard = None) -> None:  # type: ignore[assignment]
    async def go() -> None:
        async with serve(fake) as (f, addr):
            await asyncio.wait_for(main(f, addr), 30)

    asyncio.run(go())


# ---------------------------------------------------------------- decoupling


def _python(code: str, cwd: str) -> "subprocess.CompletedProcess[str]":
    """Run ``code`` in a fresh interpreter, in ``cwd``, with no mascc home, no mascc program and no git repository."""
    env = {k: v for k, v in os.environ.items() if not k.startswith("MASCC_")}
    env["MASCC_HOME"] = os.path.join(cwd, "no-such-home")
    env["GIT_CEILING_DIRECTORIES"] = cwd
    env["PATH"] = "/usr/bin:/bin"
    env["PYTHONPATH"] = str(SRC)
    return subprocess.run([sys.executable, "-c", code], cwd=cwd, env=env, capture_output=True, text=True, timeout=60)


def test_the_board_imports_nothing_of_awareness() -> None:
    with tempfile.TemporaryDirectory() as d:
        r = _python(
            "import sys\n"
            "from mascc import board\n"
            "board.connect('unix:/nonexistent.sock')\n"
            "loaded = sorted(m for m in sys.modules if m.startswith('mascc') and not m.startswith('mascc.board')"
            " and m not in ('mascc', 'mascc._version'))\n"
            "assert not loaded, loaded\n"
            "assert 'mascc.v1' not in sys.modules\n",
            d,
        )
        assert r.returncode == 0, r.stderr


def test_awareness_imports_nothing_of_the_board() -> None:
    with tempfile.TemporaryDirectory() as d:
        r = _python(
            "import sys, mascc\n"
            "mascc.open, mascc.Mascc, mascc.ReadObservation\n"
            "from mascc import *\n"
            "import mascc.aio\n"
            "assert not any(m.startswith('mascc.board') for m in sys.modules), sorted(sys.modules)\n",
            d,
        )
        assert r.returncode == 0, r.stderr


# ---------------------------------------------------------------- connecting


def test_addresses() -> None:
    a = board.parse_address("unix:/tmp/b.sock")
    assert (a.target, a.tls) == ("unix:/tmp/b.sock", False)
    assert board.parse_address("unix:///tmp/b.sock").target == "unix:/tmp/b.sock"
    assert board.parse_address("/tmp/b.sock").target == "unix:/tmp/b.sock"
    t = board.parse_address("board.example.com:8443", token="tok")
    assert (t.target, t.tls, t.metadata()) == ("board.example.com:8443", True, (("authorization", "Bearer tok"),))
    assert board.parse_address("https://h:1/").target == "h:1"
    assert board.parse_address("[::1]:9").target == "[::1]:9"
    for bad in ("", "nohost", "h:port", "unix:"):
        with pytest.raises(board.InvalidError):
            board.parse_address(bad)


def test_connect_sends_the_options_and_the_token_on_every_call() -> None:
    async def main(f: FakeBoard, addr: str) -> None:
        async with board.connect(addr, "secret", project="p1", board="b1", profile="fx") as b:
            assert b.hello is not None and b.hello.board == "b1"
            assert b.caller is not None and board.actor_name(b.caller) == "fx via ada"
            await b.items.post("dev", "hi")
        for c in f.calls:
            o = pb.BoardOptions.FromString(c.metadata["mascc-board-options-bin"])
            assert (o.project, o.board, o.profile) == ("p1", "b1", "fx")
            assert o.client.startswith("mascc-python/")
            assert c.metadata["authorization"] == "Bearer secret"
        assert [c.method for c in f.calls] == ["Open", "Post"]

    run(main)


def test_connect_is_awaitable_too() -> None:
    async def main(f: FakeBoard, addr: str) -> None:
        b = await board.connect(addr)
        assert "authorization" not in f.calls[0].metadata
        await b.close()
        await b.close()
        with pytest.raises(board.BoardConnectionError):
            await b.items.post("dev", "after close")

    run(main)


def test_no_service_is_a_connection_error() -> None:
    async def main() -> None:
        with tempfile.TemporaryDirectory() as d:
            with pytest.raises(board.BoardConnectionError) as e:
                await board.connect(f"unix:{d}/none.sock", timeout=2, retries=1)
            assert (e.value.code, e.value.reason) == ("unavailable", "transport") and e.value.next.startswith("No answer: retry")
            assert isinstance(e.value, board.UnavailableError)

    asyncio.run(main())


# ---------------------------------------------------------------- idempotency


def test_writes_get_a_new_idempotency_key_unless_given() -> None:
    async def main(f: FakeBoard, addr: str) -> None:
        async with board.connect(addr) as b:
            await b.items.post("dev", "one")
            await b.items.post("dev", "two")
            await b.items.post("dev", "three", idempotency_key="mine")
            t = await b.tasks.create("dev", "a task")
            await b.tasks.claim(t.task.id)
            await b.schemas.register("x.y", 1, {"type": "object"})
            await b.tasks.link(t.task.id, "i1", "related")
        keys = [r.idempotency_key for r in f.requests("Post")]
        assert keys[2] == "mine" and keys[0] and keys[1] and keys[0] != keys[1]
        for m in ("CreateTask", "ClaimTask", "RegisterSchema", "Link"):
            assert len(f.of(m)[0].request.idempotency_key) == 32, m

    run(main)


def test_a_lost_answer_is_asked_again_with_the_same_key() -> None:
    async def main(f: FakeBoard, addr: str) -> None:
        f.fail["Post"] = ["drop", "lose"]  # never reached it; then did it but the answer was lost
        async with board.connect(addr) as b:
            r = await b.items.post("dev", "once")
        assert r.header.replayed
        posts = f.requests("Post")
        assert len(posts) == 3 and len({p.idempotency_key for p in posts}) == 1
        assert [i.text for i in f.items.values()] == ["once"]

    run(main)


def test_retries_are_bounded() -> None:
    async def main(f: FakeBoard, addr: str) -> None:
        f.fail["Post"] = ["drop"] * 10
        async with board.connect(addr, retries=2) as b:
            with pytest.raises(board.BoardConnectionError):
                await b.items.post("dev", "never")
        assert len(f.of("Post")) == 3

    run(main)


def test_a_write_without_a_key_is_not_sent_twice() -> None:
    async def main(f: FakeBoard, addr: str) -> None:
        async with board.connect(addr) as b:
            p = await b.items.post("dev", "x")
            f.fail["Edit"] = ["lose"]
            with pytest.raises(board.BoardConnectionError):
                await b.items.edit(p.item.id, text="y")
            assert len(f.of("Edit")) == 1
            f.fail["Label"] = ["lose"]
            with pytest.raises(board.BoardConnectionError):
                await b.items.label(p.item.id, {"k": "v"}, expect={"k": None})
            assert len(f.of("Label")) == 1
            f.fail["Label"] = ["lose"]
            await b.items.label(p.item.id, {"k": "w"})  # no condition: doing it twice is doing it once
            assert len(f.of("Label")) == 3

    run(main)


# ---------------------------------------------------------------- requests


def test_values_become_the_wire_messages() -> None:
    async def main(f: FakeBoard, addr: str) -> None:
        async with board.connect(addr) as b:
            p = await b.items.post("dev", "look", kind="ask", title="t", to=["bob", "fx via ada"],
                                   labels={"area": "parser"}, refs=[("file", "src/a.py:1-3", "repo1"), ("item", "i0")],
                                   data=[("x.y", 1, {"n": 1})], after="c0")
            await b.items.label(p.item.id, {"a": "1"}, ["b"], expect={"a": "0", "c": None}, if_revision=3)
            await b.tasks.list("dev/", states=["open", "in_review"], owner="ada", labels=["area=parser"])
            await b.wait(cursor="c1", timeout=0.2, types=["item.posted"], task_states=["done"], to_me=True,
                         authors=["fx via ada"], kinds=["ask", "task"])
            await b.presence("idle", session="s1")
            await b.ack(["w1"], read_cursors={"dev": "c1"})
        post = f.requests("Post")[0]
        assert post.item.message_kind_name == "ask"
        assert [(a.principal, a.profile) for a in post.item.to] == [("bob", ""), ("ada", "fx")]
        assert (post.item.refs[0].kind, post.item.refs[0].value, post.item.refs[0].repo) == ("file", "src/a.py:1-3", "repo1")
        assert not post.item.refs[1].HasField("repo")
        assert post.item.data[0].data.struct_value["n"] == 1 and post.after == "c0"
        label = f.requests("Label")[0]
        assert dict(label.set) == {"a": "1"} and list(label.unset) == ["b"] and label.if_revision == 3
        assert [(e.key, e.WhichOneof("expect")) for e in label.expect] == [("a", "value"), ("c", "unset")]
        lt = f.requests("ListTasks")[0]
        assert list(lt.states) == [board.TaskState.Value("TASK_STATE_OPEN"), board.TaskState.Value("TASK_STATE_IN_REVIEW")]
        w = f.requests("Wait")[0]
        assert w.timeout_ms == 200 and list(w.filter.types) == ["mascc.board.item.posted.v1"] and w.filter.to_me
        assert list(w.filter.authors) == ["fx via ada"] and list(w.filter.kinds) == ["ask", "task"]
        assert f.requests("SetPresence")[0].presence == board.Presence.Value("PRESENCE_IDLE")
        assert f.requests("AckInbox")[0].read_cursors[0].channel == "dev"

    run(main)


@pytest.mark.parametrize("inclusive", [True, False])
def test_get_reads_one_item(inclusive: bool) -> None:
    async def main(f: FakeBoard, addr: str) -> None:
        f.before_takes_the_item = inclusive
        async with board.connect(addr) as b:
            root = await b.items.post("dev", "root")
            rep = await b.items.reply(root.item.id, "reply")
            last = await b.items.reply(root.item.id, "later")
            assert (await b.items.get(root.item.id)).text == "root"
            assert (await b.items.get(rep.item.id)).text == "reply"  # its thread was seen in an answer
            assert (await b.items.get(last.item.id)).text == "later"  # the newest
            with pytest.raises(board.NotFoundError):
                await b.items.get("i999", thread=root.item.id)

    run(main)


# ---------------------------------------------------------------- fencing tokens


def test_the_claim_token_goes_with_the_claimants_writes() -> None:
    async def main(f: FakeBoard, addr: str) -> None:
        async with board.connect(addr) as b:
            other = await b.items.post("dev", "another thread")
            t = (await b.tasks.create("dev", "the task")).task
            c = await b.tasks.claim(t.id, lease=60)
            tok = c.claim.token
            assert tok > 0 and b.tasks.token(t.id) == tok and t.id in b.tasks.held
            r = await b.items.reply(t.id, "progress")              # into the task's thread
            await b.items.reply(r.item.id, "more")                 # an item of it, seen in an answer
            await b.items.reply(other.item.id, "elsewhere")        # another thread: no token
            await b.items.reply(t.id, "unfenced", token=None)
            await b.tasks.renew(t.id, progress="half", phase="active")
            await b.tasks.renew(t.id, lease=90)
            await b.tasks.complete(t.id, "done it")
            assert b.tasks.token(t.id) is None
            await b.items.reply(t.id, "after")                     # not held any more
            t2 = (await b.tasks.create("dev", "an owner's task")).task
            await b.tasks.complete(t2.id, "as owner")              # no claim: no token
        replies = f.requests("Reply")
        assert [x.claim_token if x.HasField("claim_token") else None for x in replies] == [tok, tok, None, None, None]
        renew, longer = f.requests("RenewClaim")
        assert renew.claim_token == tok and renew.progress == "half"
        assert renew.lease_ms == 60_000 and longer.lease_ms == 90_000  # the granted lease, unless one is given
        done = f.requests("CompleteTask")
        assert done[0].claim_token == tok and done[0].result.text == "done it"
        assert not done[1].HasField("claim_token")

    run(main)


def test_a_task_named_by_its_short_key_finds_its_claim() -> None:
    async def main(f: FakeBoard, addr: str) -> None:
        async with board.connect(addr) as b:
            t = (await b.tasks.create("dev", "the task")).task
            assert t.short_key == f"dev-{t.seq}"
            tok = (await b.tasks.claim(t.id, lease=60)).claim.token
            assert b.id_of(t.short_key) == t.id and b.tasks.token(t.short_key) == tok
            await b.tasks.renew(t.short_key, progress="half")
            await b.items.reply(t.short_key, "progress")
            await b.tasks.complete(t.short_key, "done it")
            assert b.tasks.token(t.short_key) is None and b.tasks.token(t.id) is None
        assert f.requests("RenewClaim")[0].claim_token == tok
        assert f.requests("Reply")[0].claim_token == tok
        assert f.requests("CompleteTask")[0].claim_token == tok

    run(main)


def test_a_lost_claim_is_forgotten() -> None:
    async def main(f: FakeBoard, addr: str) -> None:
        async with board.connect(addr) as b:
            t = (await b.tasks.create("dev", "t")).task
            await b.tasks.claim(t.id)
            f.fail["RenewClaim"] = [board_error("claim-lost", "taken", holder="bob", next="Stop.")]
            with pytest.raises(board.ClaimLostError) as e:
                await b.tasks.renew(t.id)
            assert (e.value.reason, e.value.holder, e.value.next) == ("taken", "bob", "Stop.")
            assert b.tasks.token(t.id) is None
            with pytest.raises(board.InvalidError):
                await b.tasks.release(t.id)       # holds nothing: says so before sending
            with pytest.raises(board.ClaimLostError):
                await b.tasks.release(t.id, token=12345)  # an explicit token is sent as it is

    run(main)


# ---------------------------------------------------------------- run


def test_run_renews_at_the_servers_interval_and_completes() -> None:
    fake = FakeBoard()
    fake.renew_after_ms = [100, 100, 50]  # the claim, the first renewal, then every renewal after

    async def main(f: FakeBoard, addr: str) -> None:
        async with board.connect(addr) as b:
            t = (await b.tasks.create("dev", "t")).task

            tokens: List[int] = []

            async def work(r: board.TaskRun) -> str:
                assert r.task.id == t.id and r.token == b.tasks.token(t.id)
                tokens.append(r.token)
                r.progress("started", phase="active")
                await asyncio.sleep(0.42)
                return "all good"

            done = await b.tasks.run(t.id, work)
            assert done is not None and done.task.task.state == board.TaskState.Value("TASK_STATE_DONE")
        renewals = f.of("RenewClaim")
        start = f.of("ClaimTask")[0].at
        times = [c.at - start for c in renewals]
        # Renewals at about 0.10, 0.20, then every 0.05 (0.25, 0.30, ...): never before the interval the last answer
        # gave; the upper bounds are loose (a loaded machine), yet far below the default interval (240 s).
        assert 3 <= len(renewals) <= 8, times
        gaps = [times[0]] + [y - x for x, y in zip(times, times[1:])]
        assert 0.09 <= gaps[0] <= 0.5 and 0.09 <= gaps[1] <= 0.5, times
        assert all(0.045 <= g <= 0.3 for g in gaps[2:]), times
        assert min(gaps[2:]) < 0.09, times  # the shorter interval of the later answers was followed
        assert all(r.claim_token == tokens[0] for r in f.requests("RenewClaim"))
        assert f.requests("RenewClaim")[0].progress == "started"
        assert f.requests("RenewClaim")[0].phase == board.Phase.Value("PHASE_ACTIVE")
        assert not f.requests("RenewClaim")[1].HasField("progress")  # sent once
        c = f.requests("CompleteTask")[0]
        assert c.result.text == "all good" and c.claim_token == tokens[0]
        assert f.requests("ClaimTask")[0].task == t.id

    run(main, fake)


def test_run_fails_the_task_when_fn_raises() -> None:
    async def main(f: FakeBoard, addr: str) -> None:
        async with board.connect(addr) as b:
            t = (await b.tasks.create("dev", "t")).task

            async def work(r: board.TaskRun) -> None:
                raise RuntimeError("the parser broke")

            with pytest.raises(RuntimeError):
                await b.tasks.run(t.id, work)
            assert b.tasks.token(t.id) is None
        fail = f.requests("FailTask")[0]
        assert "RuntimeError: the parser broke" in fail.result.text and "Traceback" in fail.result.text
        assert fail.claim_token > 0 and not f.of("CompleteTask")

    run(main)


def test_run_stops_fn_when_the_claim_is_lost() -> None:
    fake = FakeBoard()
    fake.renew_after_ms = [50]

    async def main(f: FakeBoard, addr: str) -> None:
        f.fail["RenewClaim"] = [None, board_error("claim-lost", "expired")]  # the second renewal
        cancelled = asyncio.Event()
        async with board.connect(addr) as b:
            t = (await b.tasks.create("dev", "t")).task
            seen: List[board.TaskRun] = []

            async def work(r: board.TaskRun) -> None:
                seen.append(r)
                try:
                    await asyncio.sleep(10)
                except asyncio.CancelledError:
                    cancelled.set()
                    raise

            with pytest.raises(board.ClaimLostError) as e:
                await b.tasks.run(t.id, work)
            assert e.value.reason == "expired"
            await asyncio.wait_for(cancelled.wait(), 2)
            assert seen[0].lost and b.tasks.token(t.id) is None
        assert len(f.of("RenewClaim")) == 2 and not f.of("CompleteTask") and not f.of("FailTask")

    run(main, fake)


def test_run_retries_a_renewal_without_an_answer_sooner() -> None:
    fake = FakeBoard()
    fake.renew_after_ms = [200]

    async def main(f: FakeBoard, addr: str) -> None:
        f.fail["RenewClaim"] = ["drop"] * 4  # the first renewal: the call's own retries (3) and once more
        async with board.connect(addr) as b:
            t = (await b.tasks.create("dev", "t")).task

            async def work(r: board.TaskRun) -> None:
                r.progress("kept")
                await asyncio.sleep(1.0)

            start = time.monotonic()
            await b.tasks.run(t.id, work)
        renewals = f.of("RenewClaim")
        assert len(renewals) >= 5
        # The first renewal (at 0.2 s) and the call's own retries (backoffs 0.05, 0.1, 0.2 s) get no answer; the
        # next is sent 0.05 s later, not a whole interval (0.2 s): the fifth request, with the progress kept for it.
        assert renewals[4].request.progress == "kept" and renewals[4].at - start < 0.75
        assert f.of("CompleteTask")

    run(main, fake)


def test_run_with_a_plain_function_and_a_ready_task() -> None:
    async def main(f: FakeBoard, addr: str) -> None:
        async with board.connect(addr) as b:
            await b.tasks.create("dev", "t")
            where: List[Any] = []

            def work(r: board.TaskRun) -> dict:  # type: ignore[type-arg]
                where.append(threading.current_thread())
                time.sleep(0.15)
                return {"text": "from a thread", "refs": [("commit", "abc123")]}

            done = await b.tasks.run(None, work, ready_in="dev", wait=1)
            assert done is not None and where[0] is not threading.main_thread()
        claim = f.requests("ClaimTask")[0]
        assert claim.ready_in == "dev" and claim.wait_ms == 1000
        c = f.requests("CompleteTask")[0]
        assert c.result.text == "from a thread" and c.result.refs[0].value == "abc123"
        assert f.of("RenewClaim")

    run(main)


def test_run_does_nothing_more_when_fn_settles_itself() -> None:
    async def main(f: FakeBoard, addr: str) -> None:
        async with board.connect(addr) as b:
            t = (await b.tasks.create("dev", "t")).task

            async def work(r: board.TaskRun) -> None:
                await b.tasks.release(t.id, "not mine after all")

            assert await b.tasks.run(t.id, work) is None
        assert len(f.of("ReleaseClaim")) == 1 and not f.of("CompleteTask")

    run(main)


def test_cancelling_run_releases_the_claim() -> None:
    async def main(f: FakeBoard, addr: str) -> None:
        async with board.connect(addr) as b:
            t = (await b.tasks.create("dev", "t")).task

            async def work(r: board.TaskRun) -> None:
                await asyncio.sleep(10)

            job = asyncio.ensure_future(b.tasks.run(t.id, work))
            await asyncio.sleep(0.1)
            job.cancel()
            with pytest.raises(asyncio.CancelledError):
                await job
        rel = f.requests("ReleaseClaim")
        assert len(rel) == 1 and rel[0].reason == "canceled" and rel[0].claim_token > 0

    run(main)


# ---------------------------------------------------------------- events and wait


async def _take(stream: board.EventStream, n: int) -> List[board.Event]:
    out = []
    async for e in stream:
        out.append(e)
        if len(out) == n:
            break
    return out


def test_events_resume_from_the_last_cursor_when_the_connection_drops() -> None:
    fake = FakeBoard()
    fake.stream_drop_after = [2, None]

    async def main(f: FakeBoard, addr: str) -> None:
        async with board.connect(addr) as b:
            for i in range(5):
                await b.items.post("dev", f"m{i}")
            async with b.events("c0", channels=["dev"]) as s:
                got = await _take(s, 5)
                assert s.cursor == got[-1].cursor and s.subscriptions == 2
        assert [e.item.text for e in got] == [f"m{i}" for i in range(5)]
        subs = f.requests("Events")
        assert subs[0].cursor == "c0" and subs[1].cursor == got[1].cursor
        assert list(subs[1].filter.channels) == ["dev"]

    run(main, fake)


def test_events_from_now_resume_from_the_started_cursor() -> None:
    fake = FakeBoard()
    fake.stream_drop_after = [0, None]

    async def main(f: FakeBoard, addr: str) -> None:
        async with board.connect(addr) as b:
            await b.items.post("dev", "before")
            s = b.events()

            async def later() -> None:
                await asyncio.sleep(0.2)
                await b.items.post("dev", "after")

            job = asyncio.ensure_future(later())
            got = await _take(s, 1)
            await job
            await s.aclose()
        assert [e.item.text for e in got] == ["after"]
        subs = f.requests("Events")
        assert subs[0].cursor == "c1" and subs[1].cursor == "c1", "Open's cursor, then the started one"

    run(main, fake)


def test_events_without_a_cursor_lose_nothing_when_the_connection_drops_before_the_first_event() -> None:
    # Two drops before `started`, one after it with no event, one after an event; then live. Events are written
    # after the stream is opened, before the first subscription answers.
    fake = FakeBoard()
    fake.fail["Events"] = ["drop", "drop"]
    fake.stream_drop_after = [None, None, 0, 1, None]

    async def main(f: FakeBoard, addr: str) -> None:
        async with board.connect(addr) as b:
            await b.items.post("dev", "before")
            s = b.events()
            await asyncio.sleep(0.1)  # Open answered: the stream's place is c1
            for i in range(3):
                await b.items.post("dev", f"m{i}")
            got = await _take(s, 3)
            for i in range(3, 5):
                await b.items.post("dev", f"m{i}")
            got += await _take(s, 2)
            await s.aclose()
        assert [e.item.text for e in got] == [f"m{i}" for i in range(5)], "every event after the open, once, in order"
        assert [x.cursor for x in f.requests("Events")] == ["c1", "c1", "c1", "c1", "c2"], "every subscription names a cursor"

    run(main, fake)


def test_events_resume_after_a_gap_and_after_silence() -> None:
    fake = FakeBoard()
    fake.stream_gap_after = [1, None, None]
    fake.stream_silent = [False, True, False]

    async def main(f: FakeBoard, addr: str) -> None:
        async with board.connect(addr) as b:
            for i in range(3):
                await b.items.post("dev", f"m{i}")
            async with b.events("c0", progress=0.1) as s:
                s._idle = 0.3  # three progress intervals, without the margin
                got = await _take(s, 3)
        assert [e.item.text for e in got] == ["m0", "m1", "m2"]
        subs = f.requests("Events")
        assert [x.cursor for x in subs] == ["c0", "c1", "c1"] and subs[0].progress_ms == 100

    run(main, fake)


def test_events_raise_what_the_server_says() -> None:
    async def main(f: FakeBoard, addr: str) -> None:
        f.fail["Events"] = [board_error("compacted", oldest_cursor="c40")]
        async with board.connect(addr) as b:
            with pytest.raises(board.CompactedError) as e:
                await _take(b.events("c1"), 1)
            assert e.value.oldest_cursor == "c40"
            f.fail["Events"] = ["drop"]
            with pytest.raises(board.BoardConnectionError):
                await _take(b.events("c1", resume=False), 1)

    run(main)


def test_wait_returns_matches_and_resends_a_dropped_long_poll() -> None:
    async def main(f: FakeBoard, addr: str) -> None:
        async with board.connect(addr) as b:
            r = await b.wait(cursor="c0", timeout=0.1)
            assert r.timed_out and r.cursor == "c0"
            f.fail["Wait"] = ["drop"]

            async def later() -> None:
                await asyncio.sleep(0.2)
                await b.items.post("dev", "news")

            job = asyncio.ensure_future(later())
            r = await b.wait(cursor=r.cursor, timeout=5, channels=["dev"])
            await job
            assert not r.timed_out and r.events[0].item.text == "news" and r.cursor == r.events[0].cursor
        waits = f.requests("Wait")
        assert [w.cursor for w in waits] == ["c0", "c0", "c0"]

    run(main)


def test_wait_is_sent_again_for_the_rest_of_its_time() -> None:
    async def main(f: FakeBoard, addr: str) -> None:
        async with board.connect(addr, retries=1) as b:
            f.fail["Wait"] = ["drop"] * 5  # more than `retries`: a server restarting, say
            await b.items.post("dev", "news")
            r = await b.wait(cursor="c0", timeout=10, channels=["dev"])
            assert r.events[0].item.text == "news"
            f.fail["Wait"] = ["drop"] * 50
            with pytest.raises(board.BoardConnectionError):
                await b.wait(cursor="c0", timeout=0.5, channels=["dev"])
        waits = f.requests("Wait")
        assert len(waits) >= 6 and {w.cursor for w in waits} == {"c0"}
        assert waits[0].timeout_ms == 10_000 and 0 < waits[5].timeout_ms < 10_000  # what is left of it

    run(main)


def test_inbox() -> None:
    async def main(f: FakeBoard, addr: str) -> None:
        async with board.connect(addr) as b:
            r = await b.inbox(budget_bytes=100, due_only=False)
            assert r.header.cursor == "c0"
            await b.ack(read_all_to=r.header.cursor)
        assert f.requests("Inbox")[0].budget_bytes == 100 and f.requests("AckInbox")[0].read_all_to == "c0"

    run(main)


def test_mark_read_follow_unfollow() -> None:
    async def main(f: FakeBoard, addr: str) -> None:
        async with board.connect(addr) as b:
            r = await b.mark_read("r1", "c3")
            assert (r.thread, r.channel, r.cursor, r.unread) == ("r1", "dev", "c3", 0)
            await b.mark_read("root")
            assert (await b.follow("root")).following
            assert not (await b.unfollow("root")).following
        reqs = f.requests("MarkRead")
        assert [(q.thread, q.HasField("cursor")) for q in reqs] == [("r1", True), ("root", False)]
        assert [q.thread for q in f.requests("Follow")] == ["root"]
        assert [q.thread for q in f.requests("Unfollow")] == ["root"]

    run(main)


# ---------------------------------------------------------------- errors


@pytest.mark.parametrize("code,cls", [
    ("invalid", board.InvalidError),
    ("not-found", board.NotFoundError),
    ("conflict", board.ConflictError),
    ("claim-lost", board.ClaimLostError),
    ("not-claimable", board.NotClaimableError),
    ("wrong-state", board.WrongStateError),
    ("terminal", board.TerminalError),
    ("cycle", board.CycleError),
    ("compacted", board.CompactedError),
    ("unauthenticated", board.UnauthenticatedError),
    ("forbidden", board.ForbiddenError),
    ("exhausted", board.ExhaustedError),
    ("unsupported", board.UnsupportedError),
    ("internal", board.InternalError),
])
def test_each_code_is_its_own_exception(code: str, cls: type) -> None:
    async def main(f: FakeBoard, addr: str) -> None:
        f.fail["Post"] = [board_error(code, "why", message="it failed")]
        async with board.connect(addr) as b:
            with pytest.raises(cls) as e:
                await b.items.post("dev", "x")
        err = e.value
        assert isinstance(err, board.BoardError)
        assert (err.code, err.reason, err.message, err.revision) == (code, "why", "it failed", 7)
        assert err.next  # the spec's next step when the server gives none
        assert "Next:" in str(err) and err.detail is not None
        assert len(f.of("Post")) == 1  # an answer is not retried

    run(main)


def test_the_fields_of_each_code() -> None:
    async def main(f: FakeBoard, addr: str) -> None:
        cases = [
            (board_error("conflict", "label-mismatch", labels={"k": "v"}), "labels", {"k": "v"}),
            (board_error("conflict", "revision", current_revision=12), "current_revision", 12),
            (board_error("conflict", "newer", newer=["i3", "i4"]), "newer", ["i3", "i4"]),
            (board_error("not-claimable", "claimed", holder="bob"), "holder", "bob"),
            (board_error("wrong-state", "claimed", state="claimed"), "state", "claimed"),
            (board_error("terminal", "done", state="done"), "state", "done"),
            (board_error("cycle", path=["a", "b", "a"]), "path", ["a", "b", "a"]),
            (board_error("forbidden", "post", verb="post", channel="dev", decided_by="g1"), "decided_by", "g1"),
            (board_error("exhausted", "rate", retry_after_ms=1500), "retry_after", 1.5),
            (board_error("brand-new-code", "x"), "code", "brand-new-code"),
        ]
        async with board.connect(addr) as b:
            for d, attr, want in cases:
                f.fail["Post"] = [d]
                with pytest.raises(board.BoardError) as e:
                    await b.items.post("dev", "x")
                assert getattr(e.value, attr) == want, (d.code, attr)
            assert isinstance(e.value, board.InternalError)
            f.fail["Post"] = [board_error("unavailable", "store")] * 2  # an answer, but "retry": sent again
            await b.items.post("dev", "x")
            f.fail["Post"] = [board_error("unavailable", "shutting-down")] * 9
            with pytest.raises(board.UnavailableError):
                await b.items.post("dev", "x")

    run(main)


def test_a_status_without_the_detail_is_no_answer() -> None:
    async def main(f: FakeBoard, addr: str) -> None:
        async with board.connect(addr, retries=0) as b:
            f.fail["Inbox"] = ["drop"]
            with pytest.raises(board.BoardConnectionError) as e:
                await b.inbox()
            assert (e.value.code, e.value.reason) == ("unavailable", "transport")
            assert e.value.detail is None and "UNAVAILABLE" in e.value.message

    run(main)


def test_a_message_kind_is_an_open_name() -> None:
    """spec/board.md §7.1: a kind is sent and read by name."""
    async def main(f: FakeBoard, addr: str) -> None:
        async with board.connect(addr) as b:
            await b.items.post("dev", "look", kind="review.ready")
            await b.items.post("dev", "found", kind="evidence")
        posts = f.requests("Post")
        assert [p.item.message_kind_name for p in posts] == ["review.ready", "evidence"]
        assert board.kind_of(board.Item(message_kind_name="review.ready")) == "review.ready"
        assert board.kind_of(board.Item(kind="task")) == ""
        assert board.DEFAULT_REQUESTS == {"ask": ("answer",), "proposal": ("accept", "reject")}

    run(main)

