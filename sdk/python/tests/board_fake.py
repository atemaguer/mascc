"""A fake board service in the test's own process: the generated ``Board`` servicer over a Unix socket, implementing
only what the client's own logic needs to be tested (options and tokens, idempotency keys, claims and renewals,
the event stream's resumption, errors). It is not a board: no grants, no readiness, no wakes, no state machine beyond
"a claim is held by its token". Tests script it through its attributes: ``fail`` queues a failure for the next call of
a method, ``calls`` records every request with its metadata.
"""

from __future__ import annotations

import asyncio
import contextlib
import os
import shutil
import tempfile
import time
from collections import defaultdict
from typing import Any, AsyncIterator, Dict, List, Optional, Tuple

import grpc
import grpc.aio
from google.rpc import status_pb2  # type: ignore[import-untyped]

from mascc.board.v1 import board_pb2 as pb
from mascc.board.v1 import board_pb2_grpc, error_pb2, events_pb2, types_pb2

# What a queued failure does: "drop" fails the call with a transport status (no BoardError) before doing it; "lose"
# does the call, then fails it the same way (the answer is lost); a BoardError fails it with that detail.
Failure = Any

STATUS = {
    "invalid": grpc.StatusCode.INVALID_ARGUMENT,
    "not-found": grpc.StatusCode.NOT_FOUND,
    "conflict": grpc.StatusCode.ABORTED,
    "claim-lost": grpc.StatusCode.FAILED_PRECONDITION,
    "not-claimable": grpc.StatusCode.FAILED_PRECONDITION,
    "wrong-state": grpc.StatusCode.FAILED_PRECONDITION,
    "terminal": grpc.StatusCode.FAILED_PRECONDITION,
    "cycle": grpc.StatusCode.FAILED_PRECONDITION,
    "compacted": grpc.StatusCode.OUT_OF_RANGE,
    "unauthenticated": grpc.StatusCode.UNAUTHENTICATED,
    "forbidden": grpc.StatusCode.PERMISSION_DENIED,
    "exhausted": grpc.StatusCode.RESOURCE_EXHAUSTED,
    "unsupported": grpc.StatusCode.UNIMPLEMENTED,
    "unavailable": grpc.StatusCode.UNAVAILABLE,
    "internal": grpc.StatusCode.INTERNAL,
}


def board_error(code: str, reason: str = "", message: str = "", next: str = "", **fields: Any) -> error_pb2.BoardError:  # noqa: A002
    d = error_pb2.BoardError(code=code, reason=reason, message=message or f"{code} {reason}".strip(), next=next,
                             revision=7)
    for k, v in fields.items():
        if isinstance(v, list):
            getattr(d, k).extend(v)
        elif isinstance(v, dict):
            getattr(d, k).update(v)
        else:
            setattr(d, k, v)
    return d


class Dropped(Exception):
    pass


class Call:
    def __init__(self, method: str, request: Any, metadata: Dict[str, Any]) -> None:
        self.method = method
        self.request = request
        self.metadata = metadata
        self.at = time.monotonic()


class FakeBoard(board_pb2_grpc.BoardServicer):
    def __init__(self) -> None:
        self.calls: List[Call] = []
        self.fail: Dict[str, List[Failure]] = defaultdict(list)
        self.revision = 0
        self.items: Dict[str, types_pb2.Item] = {}
        self.claims: Dict[str, types_pb2.Claim] = {}
        self.keys: Dict[str, Tuple[bytes, Any]] = {}
        self.log: List[events_pb2.Event] = []
        self._logged: Optional[asyncio.Condition] = None
        self.renew_after_ms: List[int] = [100]
        """The renew_after_ms of each claim answer in turn (the last one repeats)."""
        self.renewals = 0
        self.stream_drop_after: List[Optional[int]] = []
        """Per subscription in turn: end it with a transport failure after this many events (None: never)."""
        self.stream_gap_after: List[Optional[int]] = []
        """Per subscription in turn: send a gap after this many events."""
        self.stream_silent: List[bool] = []
        """Per subscription in turn: send nothing at all, not even `started`."""
        self.before_takes_the_item = True
        """Whether ``Read``'s ``before=<item id>`` includes that item (the position just after it, spec/board.md
        §8.3); False: the items before it, as ``mascc board serve`` reads it."""

    # ------------------------------------------------------------ helpers

    @property
    def logged(self) -> asyncio.Condition:
        """Notified when an event is appended (made in the server's loop: Python 3.9 binds it at creation)."""
        if self._logged is None:
            self._logged = asyncio.Condition()
        return self._logged

    def of(self, method: str) -> List[Call]:
        return [c for c in self.calls if c.method == method]

    def requests(self, method: str) -> List[Any]:
        return [c.request for c in self.of(method)]

    def cursor(self) -> str:
        return f"c{self.revision}"

    def header(self, replayed: bool = False) -> pb.ResponseHeader:
        return pb.ResponseHeader(revision=self.revision, cursor=self.cursor(), replayed=replayed)

    def position(self, cursor: Optional[str]) -> int:
        """The revision a cursor (or an item id) is just after."""
        if not cursor:
            return self.revision
        if cursor in self.items:
            return self.items[cursor].revision
        return int(cursor[1:])

    async def append(self, type_: str, item: Optional[types_pb2.Item] = None, **kw: Any) -> events_pb2.Event:
        self.revision += 1
        e = events_pb2.Event(id=f"e{self.revision}", type=type_, revision=self.revision, cursor=self.cursor(), **kw)
        if item is not None:
            e.item.CopyFrom(item)
            e.channel = item.channel
            e.thread = item.thread
        async with self.logged:
            self.log.append(e)
            self.logged.notify_all()
        return e

    async def abort(self, context: Any, d: error_pb2.BoardError) -> None:
        code = STATUS.get(d.code, grpc.StatusCode.UNKNOWN)
        st = status_pb2.Status(code=code.value[0], message=d.message)
        st.details.add().Pack(d)
        await context.abort(code, d.message,
                            trailing_metadata=(("grpc-status-details-bin", st.SerializeToString()),))

    async def enter(self, method: str, request: Any, context: Any) -> Optional[str]:
        """Record the call; do its queued failure. Returns "lose" when the answer is to be lost after the call."""
        md = {}
        for k, v in context.invocation_metadata() or ():
            md[k] = v
        self.calls.append(Call(method, request, md))
        # A short key names its item, as the server resolves it (spec/board.md §15.4): the handlers below see ids.
        for field in ("task", "to_item", "item"):
            v = getattr(request, field, None) if request.DESCRIPTOR.fields_by_name.get(field) else None
            if isinstance(v, str) and v:
                setattr(request, field, next((i.id for i in self.items.values() if i.short_key == v), v))
        queue = self.fail.get(method)
        if not queue:
            return None
        f = queue.pop(0)
        if f == "drop":
            await context.abort(grpc.StatusCode.UNAVAILABLE, "connection reset")
        if f == "lose":
            return "lose"
        if isinstance(f, error_pb2.BoardError):
            await self.abort(context, f)
        return None

    async def leave(self, how: Optional[str], context: Any, r: Any) -> Any:
        if how == "lose":
            await context.abort(grpc.StatusCode.UNAVAILABLE, "connection reset")
        return r

    def replay(self, key: str, request: Any) -> Optional[Any]:
        if key and key in self.keys:
            digest, r = self.keys[key]
            if digest != request.SerializeToString(deterministic=True):
                return "reused"
            out = type(r)()
            out.CopyFrom(r)
            out.header.replayed = True
            return out
        return None

    def remember(self, key: str, request: Any, r: Any) -> None:
        if key:
            self.keys[key] = (request.SerializeToString(deterministic=True), r)

    async def new_item(self, channel: str, d: pb.ItemDraft, kind: str = "message", thread: str = "",
                       reply_to: str = "") -> types_pb2.Item:
        rev = self.revision + 1
        it = types_pb2.Item(id=f"i{rev}", kind=kind, channel=channel, seq=rev, message_kind_name=d.message_kind_name,
                            author=types_pb2.Actor(principal="ada"), tier=types_pb2.TIER_PERSON, title=d.title,
                            text=d.text, revision=rev, created_at=int(time.time() * 1000))
        it.thread = thread or it.id
        it.short_key = f"{channel}-{rev}"
        if reply_to:
            it.reply_to = reply_to
        it.to.extend(d.to)
        it.labels.update(d.labels)
        it.data.extend(d.data)
        it.refs.extend(d.refs)
        self.items[it.id] = it
        await self.append("mascc.board.item.posted.v1", it, subject=it.id)
        return it

    def claim_answer(self) -> int:
        i = min(self.renewals, len(self.renew_after_ms) - 1)
        return self.renew_after_ms[i]

    async def check_token(self, context: Any, task: str, token: Optional[int]) -> None:
        c = self.claims.get(task)
        if token is not None and (c is None or c.token != token):
            await self.abort(context, board_error("claim-lost", "stale", holder="bob" if c else ""))

    # ------------------------------------------------------------ the calls

    async def Open(self, request: pb.OpenRequest, context: Any) -> pb.OpenResponse:
        how = await self.enter("Open", request, context)
        o = pb.BoardOptions()
        for k, v in context.invocation_metadata() or ():
            if k == "mascc-board-options-bin":
                o.ParseFromString(v)
        caller = types_pb2.Actor(principal="ada", profile=o.profile, kind="person")
        r = pb.OpenResponse(header=self.header(), server="fake/0", project=o.project or "default",
                            board=o.board or "main", caller=caller, tier=types_pb2.TIER_PERSON, parts=["core", "tasks"])
        return await self.leave(how, context, r)  # type: ignore[no-any-return]

    async def Post(self, request: pb.PostRequest, context: Any) -> pb.PostResponse:
        how = await self.enter("Post", request, context)
        old = self.replay(request.idempotency_key, request)
        if old == "reused":
            await self.abort(context, board_error("conflict", "idempotency-key-reused"))
        if old is not None:
            return await self.leave(how, context, old)  # type: ignore[no-any-return]
        it = await self.new_item(request.channel, request.item)
        r = pb.PostResponse(header=self.header(), item=it)
        self.remember(request.idempotency_key, request, r)
        return await self.leave(how, context, r)  # type: ignore[no-any-return]

    async def Reply(self, request: pb.ReplyRequest, context: Any) -> pb.ReplyResponse:
        how = await self.enter("Reply", request, context)
        parent = self.items.get(request.to_item)
        if parent is None:
            await self.abort(context, board_error("not-found", "item"))
        assert parent is not None
        if request.HasField("claim_token"):
            await self.check_token(context, parent.thread, request.claim_token)
        it = await self.new_item(parent.channel, request.item, thread=parent.thread, reply_to=parent.id)
        return await self.leave(how, context, pb.ReplyResponse(header=self.header(), item=it))  # type: ignore[no-any-return]

    async def Edit(self, request: pb.EditRequest, context: Any) -> pb.EditResponse:
        how = await self.enter("Edit", request, context)
        it = self.items[request.item]
        if request.HasField("text"):
            it.text = request.text
        return await self.leave(how, context, pb.EditResponse(header=self.header(), item=it))  # type: ignore[no-any-return]

    async def Label(self, request: pb.LabelRequest, context: Any) -> pb.LabelResponse:
        how = await self.enter("Label", request, context)
        it = self.items[request.item]
        it.labels.update(request.set)
        return await self.leave(how, context, pb.LabelResponse(header=self.header(), item=it))  # type: ignore[no-any-return]

    async def Read(self, request: pb.ReadRequest, context: Any) -> pb.ReadResponse:
        how = await self.enter("Read", request, context)
        if request.WhichOneof("scope") == "thread":
            items = [i for i in self.items.values() if i.thread == request.thread]
        else:
            items = [i for i in self.items.values() if i.channel == request.channel]
        items.sort(key=lambda i: i.seq)
        if request.HasField("before"):
            end = self.position(request.before)
            if not self.before_takes_the_item and request.before in self.items:
                end -= 1
            items = [i for i in items if i.revision <= end]
        if request.HasField("after"):
            items = [i for i in items if i.revision > self.position(request.after)]
        limit = request.limit if request.HasField("limit") else 50
        r = pb.ReadResponse(header=self.header(), items=items[-limit:])
        return await self.leave(how, context, r)  # type: ignore[no-any-return]

    async def CreateTask(self, request: pb.CreateTaskRequest, context: Any) -> pb.CreateTaskResponse:
        how = await self.enter("CreateTask", request, context)
        old = self.replay(request.idempotency_key, request)
        if old is not None and old != "reused":
            return await self.leave(how, context, old)  # type: ignore[no-any-return]
        it = await self.new_item(request.channel, pb.ItemDraft(title=request.task.title, text=request.task.text),
                                 kind="task")
        it.task.state = types_pb2.TASK_STATE_OPEN
        it.task.ready = True
        r = pb.CreateTaskResponse(header=self.header(), task=it)
        self.remember(request.idempotency_key, request, r)
        return await self.leave(how, context, r)  # type: ignore[no-any-return]

    async def ClaimTask(self, request: pb.ClaimTaskRequest, context: Any) -> pb.ClaimTaskResponse:
        how = await self.enter("ClaimTask", request, context)
        old = self.replay(request.idempotency_key, request)
        if old is not None and old != "reused":
            return await self.leave(how, context, old)  # type: ignore[no-any-return]
        if request.WhichOneof("which") == "task":
            task = self.items[request.task]
        else:
            ready = [i for i in self.items.values() if i.kind == "task" and i.task.state == types_pb2.TASK_STATE_OPEN]
            if not ready:
                await self.abort(context, board_error("not-claimable", "none-ready"))
            task = ready[0]
        await self.append("mascc.board.claim.taken.v1", subject=task.id)
        lease = request.lease_ms if request.HasField("lease_ms") else 300_000
        c = types_pb2.Claim(id=f"k{self.revision}", task=task.id, holder=types_pb2.Actor(principal="ada"),
                            token=self.revision, lease_ms=lease, renew_after_ms=self.claim_answer())
        self.claims[task.id] = c
        task.task.state = types_pb2.TASK_STATE_CLAIMED
        r = pb.ClaimTaskResponse(header=self.header(), task=task, claim=c)
        self.remember(request.idempotency_key, request, r)
        return await self.leave(how, context, r)  # type: ignore[no-any-return]

    async def RenewClaim(self, request: pb.RenewClaimRequest, context: Any) -> pb.RenewClaimResponse:
        how = await self.enter("RenewClaim", request, context)
        await self.check_token(context, request.task, request.claim_token)
        self.renewals += 1
        c = self.claims[request.task]
        c.renew_after_ms = self.claim_answer()
        if request.HasField("progress"):
            c.progress = request.progress
        r = pb.RenewClaimResponse(header=self.header(), claim=c, state=types_pb2.TASK_STATE_ACTIVE)
        return await self.leave(how, context, r)  # type: ignore[no-any-return]

    async def _settle(self, method: str, request: Any, context: Any, state: int) -> Any:
        how = await self.enter(method, request, context)
        has = request.DESCRIPTOR.fields_by_name["claim_token"].has_presence
        tok = request.claim_token if (not has or request.HasField("claim_token")) else None
        await self.check_token(context, request.task, tok)
        self.claims.pop(request.task, None)
        task = self.items[request.task]
        task.task.state = state  # type: ignore[assignment]
        await self.append("mascc.board.task.state.v1", subject=task.id)
        return how, task

    async def ReleaseClaim(self, request: pb.ReleaseClaimRequest, context: Any) -> pb.ReleaseClaimResponse:
        how, task = await self._settle("ReleaseClaim", request, context, types_pb2.TASK_STATE_OPEN)
        return await self.leave(how, context, pb.ReleaseClaimResponse(header=self.header(), task=task))  # type: ignore[no-any-return]

    async def CompleteTask(self, request: pb.CompleteTaskRequest, context: Any) -> pb.CompleteTaskResponse:
        how, task = await self._settle("CompleteTask", request, context, types_pb2.TASK_STATE_DONE)
        return await self.leave(how, context, pb.CompleteTaskResponse(header=self.header(), task=task))  # type: ignore[no-any-return]

    async def FailTask(self, request: pb.FailTaskRequest, context: Any) -> pb.FailTaskResponse:
        how, task = await self._settle("FailTask", request, context, types_pb2.TASK_STATE_FAILED)
        return await self.leave(how, context, pb.FailTaskResponse(header=self.header(), task=task))  # type: ignore[no-any-return]

    async def RegisterSchema(self, request: pb.RegisterSchemaRequest, context: Any) -> pb.RegisterSchemaResponse:
        how = await self.enter("RegisterSchema", request, context)
        r = pb.RegisterSchemaResponse(header=self.header())
        return await self.leave(how, context, r)  # type: ignore[no-any-return]

    async def ListTasks(self, request: pb.ListTasksRequest, context: Any) -> pb.ListTasksResponse:
        how = await self.enter("ListTasks", request, context)
        tasks = [i for i in self.items.values() if i.kind == "task"]
        return await self.leave(how, context, pb.ListTasksResponse(header=self.header(), tasks=tasks))  # type: ignore[no-any-return]

    async def Link(self, request: pb.LinkRequest, context: Any) -> pb.LinkResponse:
        how = await self.enter("Link", request, context)
        await self.append("mascc.board.edge.added.v1")
        e = types_pb2.Edge(id=f"g{self.revision}", from_item=request.from_item, to_item=request.to_item,
                           type=request.type)
        return await self.leave(how, context, pb.LinkResponse(header=self.header(), edge=e))  # type: ignore[no-any-return]

    async def Inbox(self, request: pb.InboxRequest, context: Any) -> pb.InboxResponse:
        how = await self.enter("Inbox", request, context)
        return await self.leave(how, context, pb.InboxResponse(header=self.header()))  # type: ignore[no-any-return]

    async def AckInbox(self, request: pb.AckInboxRequest, context: Any) -> pb.AckInboxResponse:
        how = await self.enter("AckInbox", request, context)
        return await self.leave(how, context, pb.AckInboxResponse(header=self.header()))  # type: ignore[no-any-return]

    async def SetPresence(self, request: pb.SetPresenceRequest, context: Any) -> pb.SetPresenceResponse:
        how = await self.enter("SetPresence", request, context)
        return await self.leave(how, context, pb.SetPresenceResponse(header=self.header()))  # type: ignore[no-any-return]

    async def MarkRead(self, request: pb.MarkReadRequest, context: Any) -> pb.MarkReadResponse:
        how = await self.enter("MarkRead", request, context)
        return await self.leave(how, context, pb.MarkReadResponse(  # type: ignore[no-any-return]
            header=self.header(), thread=request.thread, channel="dev", cursor=request.cursor or "c1", unread=0))

    async def Follow(self, request: pb.FollowRequest, context: Any) -> pb.FollowResponse:
        how = await self.enter("Follow", request, context)
        return await self.leave(how, context, pb.FollowResponse(  # type: ignore[no-any-return]
            header=self.header(), thread=request.thread, channel="dev", following=True, reason="follow"))

    async def Unfollow(self, request: pb.UnfollowRequest, context: Any) -> pb.UnfollowResponse:
        how = await self.enter("Unfollow", request, context)
        return await self.leave(how, context, pb.UnfollowResponse(  # type: ignore[no-any-return]
            header=self.header(), thread=request.thread, channel="dev", following=False))

    async def Wait(self, request: pb.WaitRequest, context: Any) -> pb.WaitResponse:
        how = await self.enter("Wait", request, context)
        start = self.position(request.cursor if request.HasField("cursor") else None)
        timeout = (request.timeout_ms if request.HasField("timeout_ms") else 30_000) / 1000.0

        def after() -> List[events_pb2.Event]:
            return [e for e in self.log if e.revision > start]

        async with self.logged:
            try:
                await asyncio.wait_for(self.logged.wait_for(lambda: bool(after())), timeout)
            except asyncio.TimeoutError:
                pass
        got = after()
        r = pb.WaitResponse(header=self.header(), events=got, cursor=got[-1].cursor if got else f"c{start}",
                            timed_out=not got)
        return await self.leave(how, context, r)  # type: ignore[no-any-return]

    async def Events(self, request: pb.EventsRequest, context: Any) -> AsyncIterator[pb.EventsResponse]:
        await self.enter("Events", request, context)
        n = len(self.of("Events")) - 1
        drop = self.stream_drop_after[n] if n < len(self.stream_drop_after) else None
        gap = self.stream_gap_after[n] if n < len(self.stream_gap_after) else None
        if n < len(self.stream_silent) and self.stream_silent[n]:
            await asyncio.sleep(3600)
        pos = self.position(request.cursor if request.HasField("cursor") else None)
        yield pb.EventsResponse(started=events_pb2.EventsStarted(cursor=f"c{pos}",
                                                                 from_current=not request.HasField("cursor")))
        sent = 0
        while True:
            async with self.logged:
                await self.logged.wait_for(lambda: any(e.revision > pos for e in self.log))
                pending = [e for e in self.log if e.revision > pos]
            for e in pending:
                if drop is not None and sent >= drop:
                    await context.abort(grpc.StatusCode.UNAVAILABLE, "connection reset")
                if gap is not None and sent >= gap:
                    yield pb.EventsResponse(gap=events_pb2.EventsGap(resume_from=f"c{pos}", reason="slow"))
                    return
                yield pb.EventsResponse(event=e)
                pos = e.revision
                sent += 1


@contextlib.asynccontextmanager
async def serve(fake: Optional[FakeBoard] = None) -> AsyncIterator[Tuple[FakeBoard, str]]:
    """Run a fake on a Unix socket in a private directory; yield it and its address (``unix:<path>``)."""
    fake = fake or FakeBoard()
    d = tempfile.mkdtemp(prefix="mb-")
    path = os.path.join(d, "board.sock")
    server = grpc.aio.server()
    board_pb2_grpc.add_BoardServicer_to_server(fake, server)
    server.add_insecure_port("unix:" + path)
    await server.start()
    try:
        yield fake, "unix:" + path
    finally:
        await server.stop(0)
        shutil.rmtree(d, ignore_errors=True)
