"""An event stream opened without ``since`` (spec/grpc.md "Events"): the client asks the store's revision first
(``Revision``) and names it on every subscription, so a connection lost before the first event (even before
``started``) loses none of the events written meanwhile, at the first reconnection and at every later one. Against a
scripted server on the sandbox's socket whose streams drop where the test says; sync and asyncio."""

from __future__ import annotations

import asyncio
import os
import threading
import time
from dataclasses import dataclass
from typing import Any, Iterator, List, Optional

import grpc

import mascc
from conftest import Sandbox
from mascc.aio import open_async


@dataclass
class Plan:
    """What one Events call does: append revisions first (events written while the client is not connected), then
    ``started`` (unless ``before_started``), at most ``events`` events (None: all, and the stream stays open), then a
    drop (a status without a mascc detail, as a lost connection is)."""

    append: int
    events: Optional[int]
    before_started: bool = False


def drops() -> List[Plan]:
    """A drop before ``started``; after it with no event; after two events; then live."""
    return [Plan(2, None, before_started=True), Plan(1, 0), Plan(1, 2), Plan(1, None)]


class Scripted:
    def __init__(self, path: str, revision: int, plans: List[Plan]) -> None:
        from concurrent import futures

        from mascc.v1 import events_pb2 as epb
        from mascc.v1 import mascc_pb2 as pb
        from mascc.v1 import mascc_pb2_grpc as pbg

        self.revision = revision
        self.plans = plans
        self.asked: List[Optional[int]] = []
        self.stop = threading.Event()
        fake = self

        class Servicer(pbg.MasccServicer):
            def Open(self, req: Any, ctx: Any) -> Any:
                return pb.OpenResponse(header=pb.ResponseHeader(revision=fake.revision), server="fake/0", version="0.0.0", store="/fake/state.db", pid=1)

            def Revision(self, req: Any, ctx: Any) -> Any:
                return pb.RevisionResponse(header=pb.ResponseHeader(revision=fake.revision))

            def Events(self, req: Any, ctx: Any) -> Iterator[Any]:
                since = req.since if req.HasField("since") else None
                fake.asked.append(since)
                p = fake.plans.pop(0) if fake.plans else Plan(0, None)
                fake.revision += p.append
                frm = fake.revision if since is None else since
                if not p.before_started:
                    yield epb.EventsResponse(revision=frm, started=epb.EventsStarted(since=frm, from_current=since is None, user="me"))
                    for n, r in enumerate(range(frm + 1, fake.revision + 1)):
                        if p.events is not None and n >= p.events:
                            break
                        yield epb.EventsResponse(revision=r, event=epb.Event(revision=r, kind="begun", ts=r))
                if p.before_started or p.events is not None:
                    time.sleep(0.02)
                    ctx.abort(grpc.StatusCode.UNAVAILABLE, "the connection was lost")
                while not fake.stop.is_set() and ctx.is_active():
                    time.sleep(0.02)

        self.server = grpc.server(futures.ThreadPoolExecutor(max_workers=8))
        pbg.add_MasccServicer_to_server(Servicer(), self.server)  # type: ignore[no-untyped-call]
        here = os.getcwd()
        os.makedirs(os.path.dirname(path), exist_ok=True)
        os.chdir(os.path.dirname(path))  # bind by a short relative name: the full path may be too long
        try:
            self.server.add_insecure_port("unix:" + os.path.basename(path))
        finally:
            os.chdir(here)
        self.server.start()

    def close(self) -> None:
        self.stop.set()
        self.server.stop(0)


def test_a_stream_without_since_dropped_before_its_first_event_loses_nothing(sb: Sandbox) -> None:
    fake = Scripted(sb.socket, 5, drops())
    try:
        with mascc.open(sb.main, auto_start=False, lease_ttl=None) as m:
            st = m.events()
            got: List[int] = []
            deadline = time.monotonic() + 10
            while len(got) < 5 and time.monotonic() < deadline:
                e = st.get(0.1)
                if e is not None:
                    got.append(e["revision"])
            assert got == [6, 7, 8, 9, 10], "every event after the open, once, in order"
            assert fake.asked == [5, 5, 5, 7], "every subscription names a revision"
            st.close()
    finally:
        fake.close()


def test_on_without_since_loses_nothing_either(sb: Sandbox) -> None:
    fake = Scripted(sb.socket, 5, drops())
    try:
        with mascc.open(sb.main, auto_start=False, lease_ttl=None) as m:
            got: List[int] = []
            m.on("begun", lambda e: got.append(e["revision"]))
            deadline = time.monotonic() + 10
            while len(got) < 5 and time.monotonic() < deadline:
                time.sleep(0.02)
            assert got == [6, 7, 8, 9, 10]
            assert fake.asked == [5, 5, 5, 7]
    finally:
        fake.close()


def test_async_a_stream_without_since_dropped_before_its_first_event_loses_nothing(sb: Sandbox) -> None:
    fake = Scripted(sb.socket, 5, drops())

    async def main() -> None:
        async with await open_async(sb.main, auto_start=False, lease_ttl=None) as m:
            st = m.events()
            got: List[int] = []
            loop = asyncio.get_running_loop()
            end = loop.time() + 10
            while len(got) < 5 and loop.time() < end:
                e = await st.get(0.1)
                if e is not None:
                    got.append(e["revision"])
            assert got == [6, 7, 8, 9, 10]
            assert fake.asked == [5, 5, 5, 7]
            st.close()

    try:
        asyncio.run(main())
    finally:
        fake.close()
