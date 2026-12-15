"""The asyncio client of the board service, mascc.board.v1 (spec/board.md §10).

    from mascc import board

    async with board.connect("unix:/path/to/board.sock", profile="fx") as b:
        r = await b.items.post("dev", "hello", kind="note")
        async for e in b.events(r.header.cursor, channels=["dev"]):
            ...

Answers are the generated messages of ``mascc.board.v1`` (``PostResponse``, ``Item``, ...): their fields are the
spec's, snake_case. Arguments are Python values: actors as names (``"ada"``, ``"fx via ada"``), enums as words
(``"ask"``, ``"in_review"``), durations in seconds (``lease=300``), references and typed data as tuples or dicts.
"""

from __future__ import annotations

import asyncio
import collections
import inspect
import logging
import traceback
from typing import (Any, AsyncIterator, Callable, Dict, Generator, Iterable, List, Mapping, Optional,
                    Sequence, TypeVar, Union)

import grpc
import grpc.aio

from . import _wire as W
from ._wire import ActorLike, BlockLike, RefLike
from .errors import (BoardConnectionError, BoardError, ClaimLostError, ExhaustedError, InvalidError, NotFoundError,
                     UnavailableError)
from .v1 import board_pb2 as pb
from .v1 import board_pb2_grpc
from .v1 import events_pb2, types_pb2

__all__ = ["connect", "Board", "Items", "Schemas", "Tasks", "TaskRun", "EventStream", "AUTO"]

log = logging.getLogger("mascc.board")


_Posted = TypeVar("_Posted", pb.PostResponse, pb.ReplyResponse)


def _say_duplicate(call: str, r: _Posted) -> _Posted:
    """A post dropped as identical to an earlier one (spec/board.md §7.7) is never silent: a warning on the
    ``mascc.board`` logger names the earlier item (the answer's ``item``)."""
    if r.duplicate:
        log.warning("%s: duplicate: identical to item %s (thread %s), posted within the duplicate window; nothing new "
                    "was stored and nobody was woken", call, r.item.id, r.item.thread)
    return r


class _Auto:
    """The default of ``token=``: the token of the claim this client holds on the task, if any."""

    _instance: Optional["_Auto"] = None

    def __new__(cls) -> "_Auto":
        if cls._instance is None:
            cls._instance = super().__new__(cls)
        return cls._instance

    def __repr__(self) -> str:
        return "AUTO"


AUTO: Any = _Auto()
Token = Union[int, None, _Auto]
"""``AUTO`` (the default): the held claim's token, when this client holds one on the task; an ``int``: that token;
``None``: send none."""

DEFAULT_LEASE_MS = 300_000  # spec/board.md §6.3, when a claim says nothing
_THREADS_KEPT = 4096
# grpcio waits up to 120 s (from 1 s, doubling) before it connects again after a failure, and fails every call in
# the meantime: a restarted server would be unreachable long after it is back. Try again soon, and often.
_CHANNEL_OPTIONS = [
    ("grpc.initial_reconnect_backoff_ms", 50),
    ("grpc.min_reconnect_backoff_ms", 50),
    ("grpc.max_reconnect_backoff_ms", 1000),
    ("grpc.use_local_subchannel_pool", 1),  # each client its own connection, as in the TypeScript SDK
]
_BACKOFF_MAX = 5.0
# How long a retry waits, at most, for the channel's next attempt to connect: its longest backoff and its jitter (20%).
_RECONNECT_WAIT = 1.0 * 1.2 + 0.3


def _backoff(attempt: int) -> float:
    return float(min(_BACKOFF_MAX, 0.05 * (2 ** attempt)))


def connect(address: str, token: Optional[str] = None, *, project: Optional[str] = None, board: Optional[str] = None,
            profile: Optional[str] = None, ca: Optional[bytes] = None, timeout: float = 30.0,
            retries: int = 3) -> "_Connecting":
    """Connect to a board service and call ``Open`` (spec/board.md §10.3).

    ``address``: ``unix:<path>`` (the socket of ``mascc board serve``), or ``<host>:<port>`` over TLS (``ca``: the
    PEM roots that sign the server's certificate; default: the system's). ``token``: sent as
    ``authorization: Bearer <token>``. ``project``, ``board`` (default ``main``) and ``profile`` (the name an agent
    writes under) are the connection's options, sent with every call. ``timeout``: each call's deadline in seconds
    (calls that wait add their wait to it). ``retries``: how many times a call that is safe to send again (a read, or
    a write with an idempotency key) is sent again when there is no answer.

    Use it with ``await`` or ``async with``::

        b = await board.connect("unix:/tmp/b.sock")
        async with board.connect("unix:/tmp/b.sock") as b: ...

    Errors: ``NotFoundError`` (project, board), ``BoardConnectionError`` (no service answers)."""
    addr = W.parse_address(address, token, ca)
    return _Connecting(addr, W.options_message(project, board, profile), timeout, retries)


class _Connecting:
    """What ``connect`` returns: awaitable (the open ``Board``) and an async context manager (closed at the end)."""

    def __init__(self, addr: W.Address, options: pb.BoardOptions, timeout: float, retries: int) -> None:
        self._args = (addr, options, timeout, retries)
        self._board: Optional[Board] = None

    async def _open(self) -> "Board":
        b = Board(*self._args)
        try:
            await b.open()
        except BaseException:
            await b.close()
            raise
        return b

    def __await__(self) -> Generator[Any, None, "Board"]:
        return self._open().__await__()

    async def __aenter__(self) -> "Board":
        self._board = await self._open()
        return self._board

    async def __aexit__(self, *exc: Any) -> None:
        if self._board is not None:
            await self._board.close()


class Board:
    """A connection to one board. Made by ``connect``. ``items``, ``schemas`` and ``tasks`` hold the calls; the inbox,
    presence, events and wait are here. Use one ``Board`` per actor (``profile``): the claims it holds, and so the
    tokens it attaches, are its own."""

    def __init__(self, address: W.Address, options: pb.BoardOptions, timeout: float = 30.0, retries: int = 3) -> None:
        self.address = address
        self.options = options
        self.timeout = timeout
        self.retries = retries
        if address.tls:
            creds = grpc.ssl_channel_credentials(root_certificates=address.ca)
            self._channel = grpc.aio.secure_channel(address.target, creds, options=_CHANNEL_OPTIONS)
        else:
            # On a Unix socket the authority means nothing, and grpcio's default (the socket's path, percent-encoded)
            # is not a valid URI authority, which an HTTP/2 server may refuse (RST_STREAM, PROTOCOL_ERROR): send
            # ``localhost``, as grpc-js does.
            self._channel = grpc.aio.insecure_channel(
                address.target, options=_CHANNEL_OPTIONS + [("grpc.default_authority", "localhost")])
        self._stub = board_pb2_grpc.BoardStub(self._channel)  # type: ignore[no-untyped-call]
        self._metadata = ((W.OPTIONS_METADATA, options.SerializeToString()),) + address.metadata()
        self._closed = False
        self._threads: "collections.OrderedDict[str, str]" = collections.OrderedDict()
        self._keys: "collections.OrderedDict[str, str]" = collections.OrderedDict()
        self.hello: Optional[pb.OpenResponse] = None
        """What ``Open`` answered: the server, the project and board, the caller and its tier, the limits, the parts
        built, and the cursor when it answered (``hello.header.cursor``)."""
        self.items = Items(self)
        self.schemas = Schemas(self)
        self.tasks = Tasks(self)

    # ------------------------------------------------------------ the connection

    async def open(self) -> pb.OpenResponse:
        """Call ``Open`` again (``connect`` did): check the options, and learn who the caller is."""
        self.hello = await self._call("Open", pb.OpenRequest(options=self.options), retry=True)
        return self.hello

    @property
    def caller(self) -> Optional[types_pb2.Actor]:
        return self.hello.caller if self.hello is not None else None

    async def close(self) -> None:
        """Close the connection. The claims it holds are not released: they end by their leases, or by the next
        holder's ``release``. Safe to call twice."""
        if self._closed:
            return
        self._closed = True
        await self._channel.close()

    async def __aenter__(self) -> "Board":
        return self

    async def __aexit__(self, *exc: Any) -> None:
        await self.close()

    def __repr__(self) -> str:
        return f"Board({str(self.address)!r})"

    async def _call(self, method: str, request: Any, *, retry: bool, timeout: Optional[float] = None) -> Any:
        """One unary call. With ``retry`` (a read, or a write that is safe to send twice: it has an idempotency key or
        is idempotent), a call without an answer (a transport failure, ``unavailable``) is sent again, with the same
        request and so the same key, up to ``retries`` times."""
        attempt = 0
        while True:
            if self._closed:
                raise BoardConnectionError("this board client is closed", reason="closed")
            try:
                r = await getattr(self._stub, method)(request, metadata=self._metadata,
                                                      timeout=self.timeout + (timeout or 0.0))
            except grpc.RpcError as e:
                err = W.error_of(e)
                if retry and _no_answer(err) and attempt < self.retries and not self._closed:
                    await self._pause(_backoff(attempt))
                    attempt += 1
                    continue
                raise err from None
            self._seen(r)
            return r

    async def _pause(self, seconds: float) -> None:
        """The pause before a call is sent again. While its channel waits to connect again (after a failure, up to
        ``grpc.max_reconnect_backoff_ms`` and its jitter), grpcio fails every call at once: a retry sent then is spent
        without reaching the server, back by now, say, after a restart that took long. So it also waits, a bounded
        time, for that attempt."""
        await asyncio.sleep(seconds)
        state = grpc.ChannelConnectivity.TRANSIENT_FAILURE
        if self._closed or self._channel.get_state() != state:
            return
        try:
            await asyncio.wait_for(self._channel.wait_for_state_change(state), _RECONNECT_WAIT)
        except asyncio.TimeoutError:
            pass

    def _seen(self, r: Any) -> None:
        """Remember the thread of each item an answer carries, so that a reply into a held task's thread is fenced, and
        the id of its short key, so that a task named by its key (``dev-12``) finds the claim held on it."""
        for f in r.DESCRIPTOR.fields:
            if f.message_type is not types_pb2.Item.DESCRIPTOR:
                continue
            for it in (getattr(r, f.name) if f.is_repeated else [getattr(r, f.name)]):
                if it.id:
                    self._threads[it.id] = it.thread or it.id
                    self._threads.move_to_end(it.id)
                if it.id and it.short_key:
                    self._keys[it.short_key] = it.id
                    self._keys.move_to_end(it.short_key)
        while len(self._threads) > _THREADS_KEPT:
            self._threads.popitem(last=False)
        while len(self._keys) > _THREADS_KEPT:
            self._keys.popitem(last=False)

    def id_of(self, item: str) -> str:
        """The id of an item given by its short key (``dev-12``, spec/board.md §15.1) that this client has seen in an
        answer; else ``item`` itself. The server takes either wherever an item is named."""
        return self._keys.get(item, item)

    def thread_of(self, item: str) -> Optional[str]:
        """The thread of an item (by id or short key) this client has seen in an answer, else None."""
        return self._threads.get(self.id_of(item))

    async def delete_board(self) -> pb.DeleteBoardResponse:
        """Delete this connection's board with everything in it (spec/board.md §2.12): threads, tasks, claims,
        inboxes, grants, schemas and events. Needs ``manage`` on the board. ``deleted`` False: there was nothing to
        delete (deleted already, or a ``main`` with nothing since its last delete). Streams open on the board give its
        ``mascc.board.board.deleted.v1`` event, then raise ``NotFoundError`` (reason ``board``), and every later call on
        the board does the same until it is made again (``connect`` from a caller with ``manage`` makes it, empty).
        ``main`` is left empty, never gone. Idempotent, so it is sent again without an answer."""
        name = self.options.board if self.options.HasField("board") else "main"
        if self.hello is not None and self.hello.board:
            name = self.hello.board
        return await self._call("DeleteBoard", pb.DeleteBoardRequest(board=name), retry=True)  # type: ignore[no-any-return]

    # ------------------------------------------------------------ inbox and presence

    async def inbox(self, *, budget_bytes: Optional[int] = None, due_only: Optional[bool] = None) -> pb.InboxResponse:
        """The caller's pending wakes, a digest, and the threads it follows that have unread items (``following``,
        newest activity first, at most 100) (spec/board.md §7.4); changes nothing. Acknowledge with ``ack``."""
        req = pb.InboxRequest()
        if budget_bytes is not None:
            req.budget_bytes = budget_bytes
        if due_only is not None:
            req.due_only = due_only
        return await self._call("Inbox", req, retry=True)  # type: ignore[no-any-return]

    async def ack(self, wakes: Iterable[Union[str, types_pb2.Wake]] = (), *,
                  read_cursors: Union[Mapping[str, str], Iterable[types_pb2.ReadCursor], None] = None,
                  read_all_to: Optional[str] = None) -> pb.AckInboxResponse:
        """Acknowledge wakes (by id, or the ``Wake``) and move read cursors forward: ``{channel: cursor}``, or every
        channel's to ``read_all_to`` (a digest's cursor). Twice is a no-op, so it is sent again without an answer."""
        req = pb.AckInboxRequest(wakes=[w if isinstance(w, str) else w.id for w in wakes])
        if isinstance(read_cursors, Mapping):
            req.read_cursors.extend(types_pb2.ReadCursor(channel=c, cursor=v) for c, v in read_cursors.items())
        elif read_cursors is not None:
            req.read_cursors.extend(read_cursors)
        if read_all_to is not None:
            req.read_all_to = read_all_to
        return await self._call("AckInbox", req, retry=True)  # type: ignore[no-any-return]

    async def mark_read(self, thread: str, cursor: Optional[str] = None) -> pb.MarkReadResponse:
        """Move the caller's read cursor in a thread (its root's id, or any item of it) forward to a cursor or item id
        (None: the thread's last item); never back. Clears the caller's mentions in the thread before it
        (spec/board.md §7.4). The answer has the thread's ``unread`` count after it."""
        req = pb.MarkReadRequest(thread=thread)
        if cursor is not None:
            req.cursor = cursor
        return await self._call("MarkRead", req, retry=True)  # type: ignore[no-any-return]

    async def follow(self, thread: str) -> pb.FollowResponse:
        """Follow a thread: its items go into the digest's ``following`` section and its unread count into
        ``inbox().following`` (spec/board.md §7.4). Again: no change."""
        return await self._call("Follow", pb.FollowRequest(thread=thread), retry=True)  # type: ignore[no-any-return]

    async def unfollow(self, thread: str) -> pb.UnfollowResponse:
        """Stop following a thread, and stay out of it, whatever the caller writes or is addressed in it, until
        ``follow`` (spec/board.md §7.4)."""
        return await self._call("Unfollow", pb.UnfollowRequest(thread=thread), retry=True)  # type: ignore[no-any-return]

    async def presence(self, presence: Any, *, session: Optional[str] = None) -> pb.SetPresenceResponse:
        """Record the caller ``"active"``, ``"idle"`` or ``"gone"`` (spec/board.md §7.9)."""
        req = pb.SetPresenceRequest(presence=W.presence(presence))
        if session is not None:
            req.session = session
        return await self._call("SetPresence", req, retry=True)  # type: ignore[no-any-return]

    # ------------------------------------------------------------ the log

    def events(self, cursor: Optional[str] = None, *, filter: Optional[events_pb2.EventFilter] = None,  # noqa: A002
               channels: Sequence[str] = (), threads: Sequence[str] = (), types: Sequence[str] = (),
               to_me: bool = False, labels: Sequence[str] = (), task_states: Sequence[Any] = (),
               actors: Sequence[ActorLike] = (), authors: Sequence[ActorLike] = (), kinds: Sequence[str] = (),
               progress: Optional[float] = None, buffer: Optional[int] = None,
               resume: bool = True) -> "EventStream":
        """The events after ``cursor`` (a cursor or an item id; None: from now, that is from ``Open``'s header cursor,
        asked when the stream is made in a running loop, else at its first iteration), then live, in revision order
        (spec/board.md §8.4), as an async iterator of ``Event``. ``stream.cursor`` is the position after the last
        event given (or the last ``progress``): where to resume. When the connection drops, the stream ends quietly,
        a ``gap`` comes (a slow reader) or nothing at all arrives for three progress intervals, it subscribes again
        from that cursor, so no event is lost or given twice; ``resume=False``: it raises instead.
        ``CompactedError`` when the cursor is behind the board's retention. The filter is ``Wait``'s."""
        f = W.event_filter(filter, channels=channels, threads=threads, types=types, to_me=to_me, labels=labels,
                           task_states=task_states, actors=actors, authors=authors, kinds=kinds)
        return EventStream(self, cursor, f, W.ms(progress), buffer, resume)

    async def wait(self, filter: Optional[events_pb2.EventFilter] = None, cursor: Optional[str] = None,  # noqa: A002
                   timeout: Optional[float] = None, *, limit: Optional[int] = None, channels: Sequence[str] = (),
                   threads: Sequence[str] = (), types: Sequence[str] = (), to_me: bool = False,
                   labels: Sequence[str] = (), task_states: Sequence[Any] = (),
                   actors: Sequence[ActorLike] = (), authors: Sequence[ActorLike] = (),
                   kinds: Sequence[str] = ()) -> pb.WaitResponse:
        """Selective receive (spec/board.md §8.5): return as soon as an event after ``cursor`` matches the filter,
        or after ``timeout`` seconds (default 30, at most 300) with ``timed_out``. Continue from the answer's
        ``cursor``. A long-poll the transport drops is sent again with the same cursor."""
        req = pb.WaitRequest(filter=W.event_filter(filter, channels=channels, threads=threads, types=types,
                                                   to_me=to_me, labels=labels, task_states=task_states,
                                                   actors=actors, authors=authors, kinds=kinds))
        if cursor is not None:
            req.cursor = cursor
        if limit is not None:
            req.limit = limit
        # A long-poll without an answer (the connection dropped, the server restarted) is sent again from the same
        # cursor for the rest of its time, not only ``retries`` times: nothing it waits for is lost meanwhile.
        wait_s = timeout if timeout is not None else 30.0
        loop = asyncio.get_running_loop()
        deadline = loop.time() + wait_s
        attempt = 0
        while True:
            left = max(0.0, deadline - loop.time())
            if timeout is not None or attempt > 0:
                req.timeout_ms = max(1, W.ms(left) or 0)  # 0 would be the server's default
            try:
                return await self._call("Wait", req, retry=False, timeout=left)  # type: ignore[no-any-return]
            except BoardError as e:
                if not _no_answer(e) or self._closed:
                    raise
                pause = _backoff(attempt)
                if loop.time() + pause >= deadline and attempt >= self.retries:
                    raise
                await self._pause(pause)
                attempt += 1


def _no_answer(e: BoardError) -> bool:
    """No answer, or the server's "retry": a call safe to send twice is sent again."""
    if isinstance(e, BoardConnectionError):
        return e.retriable
    return isinstance(e, UnavailableError)


def _item_filter(req: Any, labels: Sequence[str], refs: Sequence[str], authors: Sequence[ActorLike],
                 kinds: Sequence[str]) -> None:
    """Add the filters of ``Read`` and ``Threads`` (spec/board.md §8.6) to a request."""
    req.labels.extend(labels)
    req.refs.extend(refs)
    req.authors.extend(a if isinstance(a, str) else W.actor_name(a) for a in authors)
    req.kinds.extend(kinds)


def _opt(req: Any, **fields: Any) -> Any:
    for k, v in fields.items():
        if v is not None:
            setattr(req, k, v)
    return req


# ---------------------------------------------------------------- items


class Items:
    """Messages, threads, labels (spec/board.md §3, §7): ``board.items``."""

    def __init__(self, b: Board) -> None:
        self._b = b

    async def post(self, channel: str, text: str = "", *, kind: Any = None, title: str = "",
                   to: Iterable[ActorLike] = (), labels: Optional[Mapping[str, str]] = None,
                   data: Iterable[BlockLike] = (), refs: Iterable[RefLike] = (), after: Optional[str] = None,
                   caused_by: Optional[str] = None, idempotency_key: Optional[str] = None) -> pb.PostResponse:
        """Post a root item in ``channel`` (created by its first post). ``kind``: an open name (§7.1): ``note``
        (default), ``evidence``, a product's own; the requests ``ask`` and ``proposal`` wake their addressees
        (``DEFAULT_REQUESTS``); read an item's with ``kind_of``. ``after``: fail with ``ConflictError``
        (reason ``newer``) if the channel has an item after this cursor or id. ``idempotency_key``: default a new
        one, kept for the retries of this call. The answer's ``deliveries`` say what happened to each wake. An item
        identical to one this author posted in the same place within the window (§7.7) is not stored: the answer has
        ``duplicate`` true and the earlier item, and a warning is logged on ``mascc.board``."""
        req = pb.PostRequest(channel=channel, idempotency_key=idempotency_key or W.new_key(),
                             item=W.item_draft(text, kind=kind, title=title, to=to, labels=labels, data=data, refs=refs))
        _opt(req, after=after, caused_by=caused_by)
        r: pb.PostResponse = await self._b._call("Post", req, retry=True)
        return _say_duplicate("post", r)

    async def reply(self, to_item: str, text: str = "", *, kind: Any = None, title: str = "",
                    to: Iterable[ActorLike] = (), labels: Optional[Mapping[str, str]] = None,
                    data: Iterable[BlockLike] = (), refs: Iterable[RefLike] = (), after: Optional[str] = None,
                    caused_by: Optional[str] = None, idempotency_key: Optional[str] = None,
                    token: Token = AUTO) -> pb.ReplyResponse:
        """Reply in the thread of ``to_item`` (its root, or any item of it). ``kind``: ``note`` (default), and
        ``answer`` to an ask, ``accept``/``reject`` to a proposal. In the thread of a task this client holds, the
        claim's token is attached (``token=``: see ``Token``); a stale one fails with ``ClaimLostError``."""
        req = pb.ReplyRequest(to_item=to_item, idempotency_key=idempotency_key or W.new_key(),
                              item=W.item_draft(text, kind=kind, title=title, to=to, labels=labels, data=data, refs=refs))
        _opt(req, after=after, caused_by=caused_by)
        tasks = self._b.tasks
        held = tasks._held_for(to_item)
        tok = tasks._token(held, token) if held is not None else (token if isinstance(token, int) else None)
        if tok is not None:
            req.claim_token = tok
        try:
            r: pb.ReplyResponse = await self._b._call("Reply", req, retry=True)
            return _say_duplicate("reply", r)
        except ClaimLostError:
            if held is not None:
                tasks._drop(held, tok)
            raise

    async def edit(self, item: str, *, title: Optional[str] = None, text: Optional[str] = None,
                   data: Optional[Iterable[BlockLike]] = None, refs: Optional[Iterable[RefLike]] = None,
                   to: Optional[Iterable[ActorLike]] = None, if_revision: Optional[int] = None) -> pb.EditResponse:
        """Change an item's title, text, data, refs or addressees (spec/board.md §3.4); what is None is kept.
        ``if_revision``: fail with ``ConflictError`` (reason ``revision``) unless the item is at that revision."""
        req = pb.EditRequest(item=item)
        _opt(req, title=title, text=text, if_revision=if_revision)
        if data is not None:
            req.data.extend(W.block(x) for x in data)
            req.replace_data = True
        if refs is not None:
            req.refs.extend(W.ref(x) for x in refs)
            req.replace_refs = True
        if to is not None:
            req.to.extend(W.actor(x) for x in to)
            req.replace_to = True
        return await self._b._call("Edit", req, retry=False)  # type: ignore[no-any-return]

    async def delete(self, item: str, *, if_revision: Optional[int] = None) -> pb.DeleteResponse:
        """Leave a tombstone (spec/board.md §3.4). A task cannot be deleted: cancel it."""
        return await self._b._call("Delete", _opt(pb.DeleteRequest(item=item), if_revision=if_revision),  # type: ignore[no-any-return]
                                   retry=False)

    async def react(self, item: str, reaction: str, *, remove: bool = False) -> pb.ReactResponse:
        """Add (or ``remove``) the caller's reaction, e.g. ``"+1"``. Reactions wake nobody."""
        return await self._b._call("React", pb.ReactRequest(item=item, reaction=reaction, remove=remove),  # type: ignore[no-any-return]
                                   retry=True)

    async def label(self, item: str, set: Optional[Mapping[str, str]] = None,  # noqa: A002
                    unset: Iterable[str] = (), *, expect: Optional[Mapping[str, Optional[str]]] = None,
                    if_revision: Optional[int] = None) -> pb.LabelResponse:
        """Set and remove labels in one write (spec/board.md §3.5). ``expect`` makes it a compare-and-set: for each
        key, the value it must have now, or None for "must be unset"; any that fails fails the whole write with
        ``ConflictError`` (reason ``label-mismatch``, ``labels``: the values now). The ``mascc.`` keys are the
        board's (``InvalidError``, reason ``reserved-label``). A conditional label is not sent again without an
        answer (the first may have applied): read the item and decide."""
        req = pb.LabelRequest(item=item, set=dict(set or {}), unset=list(unset))
        for k, v in (expect or {}).items():
            req.expect.append(types_pb2.LabelExpectation(key=k, unset=True) if v is None
                              else types_pb2.LabelExpectation(key=k, value=v))
        _opt(req, if_revision=if_revision)
        conditional = bool(expect) or if_revision is not None
        return await self._b._call("Label", req, retry=not conditional)  # type: ignore[no-any-return]

    async def read(self, channel: Optional[str] = None, *, thread: Optional[str] = None, after: Optional[str] = None,
                   before: Optional[str] = None, limit: Optional[int] = None, labels: Sequence[str] = (),
                   refs: Sequence[str] = (), authors: Sequence[ActorLike] = (),
                   kinds: Sequence[str] = ()) -> pb.ReadResponse:
        """The items of a channel or of a thread, in seq order (spec/board.md §8.6): after a cursor or before one
        (neither: the newest ``limit``, default 50). Tombstones are included. ``Wait`` or ``events`` from the
        answer's ``header.cursor`` misses nothing.

        Filters keep the items every one given matches, and ``limit`` and ``more`` count those: ``labels``
        (``"key=value"``, or ``"key"`` for any value; all must match), ``refs`` (``"kind:value"``, or ``"kind"``;
        all must match), ``authors`` (one of them wrote it, exactly) and ``kinds`` (an item kind or a message kind;
        one must match)."""
        if (channel is None) == (thread is None):
            raise TypeError("read: give a channel or a thread")
        req = pb.ReadRequest(channel=channel) if channel is not None else pb.ReadRequest(thread=thread)
        _opt(req, after=after, before=before, limit=limit)
        _item_filter(req, labels, refs, authors, kinds)
        return await self._b._call("Read", req, retry=True)  # type: ignore[no-any-return]

    async def get(self, item: str, *, thread: Optional[str] = None) -> types_pb2.Item:
        """One item by id. mascc.board.v1 has no call for one item: this reads its thread around it (``thread``: the
        item's thread, needed for a reply this client has not seen; default: the item's own, a root's), in at most
        three reads. ``NotFoundError`` when it is not there."""
        th = thread or self._b.thread_of(item) or item

        def found(r: pb.ReadResponse) -> Optional[types_pb2.Item]:
            return next((it for it in r.items if it.id == item), None)

        # Whether ``before=<id>`` takes in the item itself (the position just after it, spec/board.md §8.3) or not
        # (``mascc board serve`` today), one of these reads has it: the item before the next one, or the newest.
        try:
            it = found(await self.read(thread=th, before=item, limit=1))
        except InvalidError as e:
            if e.reason != "cursor":
                raise
            raise NotFoundError("not-found", f"no item {item} on this board", reason="item") from None
        if it is None:
            nxt = await self.read(thread=th, after=item, limit=1)
            r = await (self.read(thread=th, before=nxt.items[0].id, limit=2) if nxt.items
                       else self.read(thread=th, limit=1))
            it = found(r)
        if it is None:
            raise NotFoundError("not-found", f"no item {item} in thread {th}", reason="item")
        return it

    async def threads(self, channel: str, *, before: Optional[str] = None, limit: Optional[int] = None,
                      labels: Sequence[str] = (), refs: Sequence[str] = (), authors: Sequence[ActorLike] = (),
                      kinds: Sequence[str] = (), task_states: Sequence[Any] = ()) -> pb.ThreadsResponse:
        """A channel's threads, newest activity first: each root, its reply count, its last item, and the caller's
        ``unread`` count and whether it is ``following`` it (spec/board.md §7.4). The filters are ``read``'s, on
        each thread's root; ``task_states`` keeps the threads whose root is a task in one of them (§8.6)."""
        req = _opt(pb.ThreadsRequest(channel=channel), before=before, limit=limit)
        _item_filter(req, labels, refs, authors, kinds)
        req.task_states.extend(W.task_state(s) for s in task_states)
        return await self._b._call("Threads", req, retry=True)  # type: ignore[no-any-return]

    async def channels(self, prefix: str = "") -> pb.ChannelsResponse:
        """The channels under ``prefix`` (ending in ``/``; empty: all), with the caller's unread and mention counts."""
        return await self._b._call("Channels", pb.ChannelsRequest(prefix=prefix), retry=True)  # type: ignore[no-any-return]


# ---------------------------------------------------------------- schemas


class Schemas:
    """Typed data's schemas (spec/board.md §3.6): ``board.schemas``."""

    def __init__(self, b: Board) -> None:
        self._b = b

    async def register(self, name: str, version: int, document: Mapping[str, Any], *,
                       idempotency_key: Optional[str] = None) -> pb.RegisterSchemaResponse:
        """Register a JSON Schema as ``name@version``, immutable: the same document again is a no-op (``existed``),
        another fails with ``ConflictError`` (reason ``schema-immutable``)."""
        req = pb.RegisterSchemaRequest(name=name, version=version, document=W.struct(document),
                                       idempotency_key=idempotency_key or W.new_key())
        return await self._b._call("RegisterSchema", req, retry=True)  # type: ignore[no-any-return]

    async def get(self, name: str, version: Optional[int] = None) -> types_pb2.Schema:
        """One schema with its document (``version`` None: the highest)."""
        r = await self._b._call("GetSchema", _opt(pb.GetSchemaRequest(name=name), version=version), retry=True)
        return r.schema  # type: ignore[no-any-return]

    async def list(self, prefix: str = "") -> List[types_pb2.Schema]:
        """The schemas under a name prefix, without their documents."""
        r = await self._b._call("ListSchemas", pb.ListSchemasRequest(prefix=prefix), retry=True)
        return list(r.schemas)


# ---------------------------------------------------------------- tasks


class Tasks:
    """Tasks and claims (spec/board.md §5, §6): ``board.tasks``.

    A claim taken here is held by this client: its fencing token (``claim.token``) is attached to the claimant's
    writes (``renew``, ``release``, ``block``, ``unblock``, ``complete``, ``fail``, and ``items.reply`` into the
    task's thread) unless ``token=`` says otherwise. It is forgotten when the claim ends: released, settled, or a
    write answered ``ClaimLostError``."""

    def __init__(self, b: Board) -> None:
        self._b = b
        self._claims: Dict[str, types_pb2.Claim] = {}

    # ------------------------------------------------------------ held claims

    @property
    def held(self) -> Dict[str, types_pb2.Claim]:
        """The claims this client holds, by task id (a copy)."""
        return dict(self._claims)

    def token(self, task: str) -> Optional[int]:
        """The fencing token of the claim this client holds on ``task``, else None."""
        c = self._claims.get(self._b.id_of(task))
        return int(c.token) if c is not None else None

    def _held_for(self, item: str) -> Optional[str]:
        """The held task whose thread ``item`` is in (the task itself, or an item seen in its thread)."""
        item = self._b.id_of(item)
        if item in self._claims:
            return item
        th = self._b.thread_of(item)
        return th if th is not None and th in self._claims else None

    def _token(self, task: str, token: Token) -> Optional[int]:
        if isinstance(token, _Auto):
            return self.token(task)
        return token

    def _need_token(self, task: str, token: Token) -> int:
        t = self._token(task, token)
        if t is None:
            raise InvalidError("invalid", f"this client holds no claim on task {task}: claim it, or pass token=",
                               reason="field")
        return t

    def _drop(self, task: str, token: Optional[int]) -> None:
        task = self._b.id_of(task)
        c = self._claims.get(task)
        if c is not None and (token is None or c.token == token):
            del self._claims[task]

    async def _fenced(self, method: str, task: str, req: Any, token: Optional[int], *, retry: bool,
                      settles: bool = False, timeout: Optional[float] = None) -> Any:
        try:
            r = await self._b._call(method, req, retry=retry, timeout=timeout)
        except ClaimLostError:
            self._drop(task, token)
            raise
        if settles:
            self._drop(task, token)
        return r

    # ------------------------------------------------------------ creating

    async def create(self, channel: str, title: str, text: str = "", *, labels: Optional[Mapping[str, str]] = None,
                     data: Iterable[BlockLike] = (), refs: Iterable[RefLike] = (), owner: Optional[ActorLike] = None,
                     pinned: Optional[ActorLike] = None, acceptance: Any = None, scope: Iterable[str] = (),
                     max_attempts: Optional[int] = None, needs: Iterable[str] = (), parent: Optional[str] = None,
                     idempotency_key: Optional[str] = None) -> pb.CreateTaskResponse:
        """Create a task in ``channel`` (spec/board.md §5). ``owner`` (default: the caller) is accountable;
        ``pinned``: only that actor may claim it (``for`` in the spec). ``acceptance``: a text, or ``(text, command)``.
        ``needs``: items it waits on (``blocks`` edges into it); ``parent``: its parent."""
        req = pb.CreateTaskRequest(channel=channel, idempotency_key=idempotency_key or W.new_key(),
                                   task=W.task_draft(title, text, labels=labels, data=data, refs=refs, owner=owner,
                                                     pinned=pinned, acceptance=acceptance, scope=scope,
                                                     max_attempts=max_attempts, needs=needs, parent=parent))
        return await self._b._call("CreateTask", req, retry=True)  # type: ignore[no-any-return]

    async def plan(self, channel: str, tasks: Iterable[Union[pb.PlannedTask, Mapping[str, Any]]],
                   edges: Iterable[Union[pb.PlannedEdge, Sequence[str]]] = (), *,
                   idempotency_key: Optional[str] = None) -> pb.PlanTasksResponse:
        """Create tasks and the edges among them in one write (spec/board.md §5.5). Each task is a ``PlannedTask``
        or a dict: ``key`` (local to the plan) and ``create``'s arguments (``title``, ``text``, ``needs``, ...), where
        ``needs`` and ``parent`` may name keys of the plan. ``edges``: extra ``(from_item, to_item, type)``. The
        answer's ``ids`` maps each key to its task's id."""
        req = pb.PlanTasksRequest(channel=channel, idempotency_key=idempotency_key or W.new_key())
        for t in tasks:
            if isinstance(t, pb.PlannedTask):
                req.tasks.append(t)
            else:
                fields = dict(t)
                key = fields.pop("key")
                req.tasks.append(pb.PlannedTask(key=key, task=W.task_draft(**fields)))
        for e in edges:
            req.edges.append(e if isinstance(e, pb.PlannedEdge)
                             else pb.PlannedEdge(from_item=e[0], to_item=e[1], type=e[2] if len(e) > 2 else "blocks"))
        return await self._b._call("PlanTasks", req, retry=True)  # type: ignore[no-any-return]

    # ------------------------------------------------------------ finding

    async def list(self, channel: str = "", *, states: Iterable[Any] = (), owner: Optional[ActorLike] = None,
                   holder: Optional[ActorLike] = None, labels: Iterable[str] = (), before: Optional[str] = None,
                   limit: Optional[int] = None) -> pb.ListTasksResponse:
        """Tasks by channel (or prefix ending in ``/``), states (``"open"``, ``"in_review"``, ...), owner, holder,
        labels (``key=value`` or ``key``)."""
        req = pb.ListTasksRequest(channel=channel, states=[W.task_state(s) for s in states], labels=list(labels))
        _opt(req, owner=_name(owner), holder=_name(holder), before=before, limit=limit)
        return await self._b._call("ListTasks", req, retry=True)  # type: ignore[no-any-return]

    async def ready(self, channel: str = "", *, labels: Iterable[str] = (),
                    limit: Optional[int] = None) -> pb.ReadyTasksResponse:
        """The ready tasks the caller may claim, oldest ready first (spec/board.md §5.4)."""
        req = _opt(pb.ReadyTasksRequest(channel=channel, labels=list(labels)), limit=limit)
        return await self._b._call("ReadyTasks", req, retry=True)  # type: ignore[no-any-return]

    # ------------------------------------------------------------ claims

    async def claim(self, task: Optional[str] = None, *, ready_in: Optional[str] = None, labels: Iterable[str] = (),
                    lease: Optional[float] = None, wait: Optional[float] = None,
                    idempotency_key: Optional[str] = None) -> pb.ClaimTaskResponse:
        """Claim ``task``, or the oldest ready task in ``ready_in`` (a channel, or a prefix ending in ``/``) with
        ``labels`` (spec/board.md §6.1). ``lease``: seconds (default the board's, 5 minutes); ``wait``: with
        ``ready_in``, wait up to this long for a ready task. The answer has the task, the ``claim`` with its fencing
        token (held by this client from now on); the task's own text is its brief. Sent again without an answer with
        the same key: the server returns the same claim. Errors: ``NotClaimableError`` (``waiting``, ``claimed``,
        ``pinned``, ``terminal``, ``none-ready``), ``NotFoundError``."""
        if (task is None) == (ready_in is None):
            raise TypeError("claim: give a task or ready_in")
        req = pb.ClaimTaskRequest(task=task) if task is not None else pb.ClaimTaskRequest(ready_in=ready_in)
        req.labels.extend(labels)
        req.idempotency_key = idempotency_key or W.new_key()
        _opt(req, lease_ms=W.ms(lease), wait_ms=W.ms(wait))
        r = await self._b._call("ClaimTask", req, retry=True, timeout=wait)
        if r.claim.token:
            c = types_pb2.Claim()
            c.CopyFrom(r.claim)
            self._claims[r.task.id or r.claim.task] = c
        return r  # type: ignore[no-any-return]

    async def renew(self, task: str, *, progress: Optional[str] = None, phase: Any = None,
                    lease: Optional[float] = None, token: Token = AUTO) -> pb.RenewClaimResponse:
        """The heartbeat (spec/board.md §6.3): start the lease again from the server's now. ``progress`` (at most
        1,024 bytes) and ``phase`` (``"active"``, ``"in_review"``) go up with it. Renew again after the answer's
        ``claim.renew_after_ms``. ``lease``: seconds; default the lease the held claim was granted (a server may
        otherwise take its own default). ``ClaimLostError`` (with its reason) when the claim ended: stop working."""
        tok = self._need_token(task, token)
        req = pb.RenewClaimRequest(task=task, claim_token=tok)
        lease_ms = W.ms(lease)
        held = self._claims.get(task)
        if lease_ms is None and held is not None and held.token == tok and held.lease_ms > 0:
            lease_ms = int(held.lease_ms)
        _opt(req, lease_ms=lease_ms, progress=progress)
        if phase is not None:
            req.phase = W.phase(phase)
        r = await self._fenced("RenewClaim", task, req, tok, retry=True)
        held = self._claims.get(task)
        if held is not None and held.token == tok and r.claim.token:
            held.CopyFrom(r.claim)
        return r  # type: ignore[no-any-return]

    async def release(self, task: str, reason: Optional[str] = None, *, token: Token = AUTO) -> pb.ReleaseClaimResponse:
        """Give the task back: open again (``reason`` kept as its progress), or failed past the attempts cap."""
        tok = self._need_token(task, token)
        req = _opt(pb.ReleaseClaimRequest(task=task, claim_token=tok), reason=reason)
        return await self._fenced("ReleaseClaim", task, req, tok, retry=False, settles=True)  # type: ignore[no-any-return]

    async def block(self, task: str, ask: Union[str, pb.ItemDraft, None] = None, *, kind: str = "ask",
                    to: Iterable[ActorLike] = (), lease: Optional[float] = None,
                    idempotency_key: Optional[str] = None, token: Token = AUTO) -> pb.BlockTaskResponse:
        """The holder waits on an answer: ``input_required``. ``ask``: the question, posted in the task's thread
        (``kind``: a request, ``ask`` by default), to its owner unless ``to``; an ``answer`` to it unblocks the task.
        ``lease``: a longer lease while waiting."""
        tok = self._need_token(task, token)
        req = pb.BlockTaskRequest(task=task, claim_token=tok, idempotency_key=idempotency_key or W.new_key())
        if isinstance(ask, pb.ItemDraft):
            req.ask.CopyFrom(ask)
        elif ask is not None:
            req.ask.CopyFrom(W.item_draft(ask, kind=kind, to=to))
        _opt(req, lease_ms=W.ms(lease))
        return await self._fenced("BlockTask", task, req, tok, retry=True)  # type: ignore[no-any-return]

    async def unblock(self, task: str, *, token: Token = AUTO) -> pb.UnblockTaskResponse:
        """Back to the state before the block."""
        tok = self._need_token(task, token)
        return await self._fenced("UnblockTask", task, pb.UnblockTaskRequest(task=task, claim_token=tok), tok,  # type: ignore[no-any-return]
                                  retry=False)

    async def complete(self, task: str, result: Any = None, *, data: Iterable[BlockLike] = (),
                       refs: Iterable[RefLike] = (), if_revision: Optional[int] = None,
                       token: Token = AUTO) -> pb.CompleteTaskResponse:
        """Done, with a result (a text, a dict ``{"text", "data", "refs"}`` or a ``TaskResult``). As the holder
        when this client holds the claim (its token is sent); else as the owner or with ``assign``, which ends any
        claim (``token=None`` forces that)."""
        tok = self._token(task, token)
        req = pb.CompleteTaskRequest(task=task, result=W.task_result(result, data=data, refs=refs))
        _opt(req, claim_token=tok, if_revision=if_revision)
        return await self._fenced("CompleteTask", task, req, tok, retry=False, settles=True)  # type: ignore[no-any-return]

    async def fail(self, task: str, result: Any = None, *, data: Iterable[BlockLike] = (),
                   refs: Iterable[RefLike] = (), if_revision: Optional[int] = None,
                   token: Token = AUTO) -> pb.FailTaskResponse:
        """Failed, with a result: as ``complete``."""
        tok = self._token(task, token)
        req = pb.FailTaskRequest(task=task, result=W.task_result(result, data=data, refs=refs))
        _opt(req, claim_token=tok, if_revision=if_revision)
        return await self._fenced("FailTask", task, req, tok, retry=False, settles=True)  # type: ignore[no-any-return]

    async def cancel(self, task: str, reason: Optional[str] = None, *,
                     if_revision: Optional[int] = None) -> pb.CancelTaskResponse:
        """Not wanted any more: the owner, or with ``assign``."""
        req = _opt(pb.CancelTaskRequest(task=task), reason=reason, if_revision=if_revision)
        r = await self._b._call("CancelTask", req, retry=False)
        self._drop(task, None)
        return r  # type: ignore[no-any-return]

    async def assign(self, task: str, *, owner: Optional[ActorLike] = None, pinned: Optional[ActorLike] = None,
                     unpin: bool = False, max_attempts: Optional[int] = None,
                     if_revision: Optional[int] = None) -> pb.AssignTaskResponse:
        """Change the owner, the actor it is pinned to (``unpin``: anyone may claim it) or its attempts cap."""
        req = pb.AssignTaskRequest(task=task, unpin=unpin)
        if owner is not None:
            req.owner.CopyFrom(W.actor(owner))
        if pinned is not None:
            req.pinned.CopyFrom(W.actor(pinned))
        _opt(req, max_attempts=max_attempts, if_revision=if_revision)
        return await self._b._call("AssignTask", req, retry=False)  # type: ignore[no-any-return]

    # ------------------------------------------------------------ edges

    async def link(self, from_item: str, to_item: str, type: str = "blocks", *,  # noqa: A002
                   data: Optional[Mapping[str, Any]] = None, idempotency_key: Optional[str] = None) -> pb.LinkResponse:
        """Add an edge (spec/board.md §2.5): ``blocks`` (``to_item`` waits for ``from_item``), ``parent``,
        ``discovered-from``, ``duplicates``, ``supersedes``, ``related``, ``validates``. ``CycleError`` (``path``)
        when a blocking edge would close a cycle; adding it again is a no-op (``existed``)."""
        req = pb.LinkRequest(from_item=from_item, to_item=to_item, type=type,
                             idempotency_key=idempotency_key or W.new_key())
        d = W.struct(data)
        if d is not None:
            req.data.CopyFrom(d)
        return await self._b._call("Link", req, retry=True)  # type: ignore[no-any-return]

    async def depend(self, task: str, on: str, *, idempotency_key: Optional[str] = None) -> pb.LinkResponse:
        """``task`` waits for ``on``: a ``blocks`` edge from ``on`` to ``task`` (``mascc task depend``)."""
        return await self.link(on, task, "blocks", idempotency_key=idempotency_key)

    async def unlink(self, edge: Optional[str] = None, *, from_item: Optional[str] = None,
                     to_item: Optional[str] = None, type: str = "blocks") -> pb.UnlinkResponse:  # noqa: A002
        """Remove an edge, by id or by its ends and type. The answer's ``readied``: tasks the removal readied."""
        if edge is not None:
            req = pb.UnlinkRequest(edge=edge)
        elif from_item is not None and to_item is not None:
            req = pb.UnlinkRequest(ends=pb.PlannedEdge(from_item=from_item, to_item=to_item, type=type))
        else:
            raise TypeError("unlink: give an edge id, or from_item and to_item")
        return await self._b._call("Unlink", req, retry=False)  # type: ignore[no-any-return]

    # ------------------------------------------------------------ run

    async def run(self, task: Optional[str], fn: Callable[["TaskRun"], Any], *, ready_in: Optional[str] = None,
                  labels: Iterable[str] = (), lease: Optional[float] = None, wait: Optional[float] = None,
                  idempotency_key: Optional[str] = None) -> Optional[pb.CompleteTaskResponse]:
        """Claim a task, run ``fn(run)`` while renewing the claim, and settle by its outcome (spec/board.md §6.7).

        ``task``: the task's id, or None with ``ready_in`` (and ``labels``, ``wait``) for the oldest ready one.
        ``fn`` is a coroutine function or a plain one (run in a thread); it gets a ``TaskRun``: the task, the claim,
        ``progress()`` to report progress with the next renewal, and ``lost``. The claim is renewed every
        ``renew_after_ms`` the server gives (renewals that get no answer are retried sooner).

        - ``fn`` returns: the task is completed with its value as the result (None, a text, a dict, a
          ``TaskResult``); the answer is returned.
        - ``fn`` raises: the task is failed with the exception and the end of its traceback, and the exception is
          raised again.
        - A renewal answers ``ClaimLostError``: ``run.lost`` is set, a coroutine ``fn`` is cancelled, and the
          ``ClaimLostError`` is raised; nothing is settled. A plain ``fn`` cannot be stopped from outside: it should
          check ``run.lost`` and return; ``run`` does not wait for it.
        - ``fn`` settled or released the task itself: nothing more is done; None is returned.
        - ``run`` is cancelled: ``fn`` is cancelled and the claim released."""
        c = await self.claim(task, ready_in=ready_in, labels=labels, lease=lease, wait=wait,
                             idempotency_key=idempotency_key)
        tr = TaskRun(self._b, c)
        if inspect.iscoroutinefunction(fn):
            work: "asyncio.Future[Any]" = asyncio.ensure_future(fn(tr))
        else:
            work = asyncio.ensure_future(asyncio.get_running_loop().run_in_executor(None, fn, tr))
        try:
            await self._keep(tr, work)
        except BoardError:
            work.cancel()
            work.add_done_callback(_consume)
            raise
        except asyncio.CancelledError:
            work.cancel()
            work.add_done_callback(_consume)
            if self._claims.get(tr.task.id, None) is not None:
                try:
                    await self.release(tr.task.id, "canceled", token=tr.token)
                except BoardError:
                    pass
            raise
        try:
            value = work.result()
        except ClaimLostError:
            self._drop(tr.task.id, tr.token)
            raise
        except Exception as e:
            if self.token(tr.task.id) == tr.token:
                await self.fail(tr.task.id, _failure_text(e), token=tr.token)
            raise
        if self.token(tr.task.id) != tr.token:
            return None
        return await self.complete(tr.task.id, value, token=tr.token)

    async def _keep(self, tr: "TaskRun", work: "asyncio.Future[Any]") -> None:
        """Renew ``tr``'s claim until ``work`` is done; raise ``ClaimLostError`` when a renewal says it ended."""
        tid = tr.task.id
        delay = _renew_after(tr.claim)
        while True:
            done, _ = await asyncio.wait({work}, timeout=delay)
            if done or self.token(tid) != tr.token:
                return
            progress, phase = tr._take()
            try:
                r = await self.renew(tid, progress=progress, phase=phase, token=tr.token)
            except ClaimLostError as e:
                tr._lose(e)
                raise
            except (BoardConnectionError, UnavailableError, ExhaustedError) as e:
                if isinstance(e, BoardConnectionError) and not e.retriable:
                    raise
                tr._put_back(progress, phase)
                delay = min(1.0, _renew_after(tr.claim) / 4)
                continue
            if r.claim.token:
                tr.claim = r.claim
            delay = _renew_after(tr.claim)


def _renew_after(c: types_pb2.Claim) -> float:
    if c.renew_after_ms > 0:
        return float(c.renew_after_ms) / 1000.0
    return 0.8 * float(c.lease_ms or DEFAULT_LEASE_MS) / 1000.0


def _failure_text(e: BaseException, limit: int = 4096) -> str:
    """The exception and the end of its traceback, at most ``limit`` bytes (a task result's text)."""
    text = "".join(traceback.format_exception(type(e), e, e.__traceback__))
    data = text.encode("utf-8")
    if len(data) <= limit:
        return text
    return "…" + data[-(limit - 3):].decode("utf-8", errors="ignore")


def _consume(f: "asyncio.Future[Any]") -> None:
    if not f.cancelled():
        f.exception()


def _name(a: Optional[ActorLike]) -> Optional[str]:
    if a is None or isinstance(a, str):
        return a
    return W.actor_name(a)


class TaskRun:
    """What ``Tasks.run`` gives ``fn``: the claimed ``task`` (an ``Item``), its ``claim`` (renewed), the ``board``, and ``token``. ``progress(text, phase=None)`` sends progress (and a phase: ``"active"``,
    ``"in_review"``) with the next renewal. ``lost`` is True once a renewal said the claim ended (``lost_error``)."""

    def __init__(self, board: Board, c: pb.ClaimTaskResponse) -> None:
        self.board = board
        self.task: types_pb2.Item = c.task
        self.claim: types_pb2.Claim = c.claim
        self.token: int = int(c.claim.token)
        self.lost_error: Optional[ClaimLostError] = None
        self._progress: Optional[str] = None
        self._phase: Any = None

    @property
    def lost(self) -> bool:
        return self.lost_error is not None

    def progress(self, text: Optional[str] = None, phase: Any = None) -> None:
        """Report progress with the next renewal (the last call before it wins)."""
        if text is not None:
            self._progress = text
        if phase is not None:
            self._phase = phase

    def _take(self) -> Any:
        p, ph = self._progress, self._phase
        self._progress = self._phase = None
        return p, ph

    def _put_back(self, progress: Optional[str], phase: Any) -> None:
        if self._progress is None:
            self._progress = progress
        if self._phase is None:
            self._phase = phase

    def _lose(self, e: ClaimLostError) -> None:
        self.lost_error = e

    def __repr__(self) -> str:
        return f"TaskRun({self.task.id!r}, token={self.token})"


# ---------------------------------------------------------------- events


class EventStream:
    """``Board.events``: an async iterator of ``Event``, resumed from ``cursor`` when its subscription drops."""

    def __init__(self, b: Board, cursor: Optional[str], f: events_pb2.EventFilter, progress_ms: Optional[int],
                 buffer: Optional[int], resume: bool) -> None:
        self._b = b
        self.cursor = cursor
        """The position after the last event given, or the last ``started``/``progress``/``gap``: resume from here."""
        self.filter = f
        self._progress_ms = progress_ms
        self._buffer = buffer
        self._resume = resume
        self._call: Any = None
        self._closed = False
        self._failures = 0
        self.subscriptions = 0
        """How many times it subscribed (1 + the resumptions)."""
        # Without anything for this long (three progress intervals, and a margin), the subscription is taken as dead.
        self._idle = 3.0 * (progress_ms if progress_ms is not None else 10_000) / 1000.0 + 5.0
        # No cursor: where the log is now (``Open``'s header cursor), asked at once, and every subscription names it
        # (one without a cursor starts at the log's end when it arrives: a drop before ``started`` would lose events).
        self._locating: "Optional[asyncio.Future[pb.OpenResponse]]" = None
        self._unplaced = cursor is None
        if cursor is None:
            try:
                asyncio.get_running_loop()
            except RuntimeError:
                pass  # not in a loop: asked at the first iteration
            else:
                self._locate()

    def _locate(self) -> None:
        self._locating = asyncio.ensure_future(self._b._call("Open", pb.OpenRequest(options=self._b.options), retry=True))
        self._locating.add_done_callback(_consume)

    async def _located(self) -> None:
        """Wait for the position asked for (asking again after a transport failure), and take it as the cursor."""
        while True:
            if self._locating is None:
                self._locate()
            assert self._locating is not None
            try:
                r = await self._locating
            except BoardError as e:
                self._locating = None
                if not _no_answer(e):
                    raise
                await self._again(e)
                continue
            self._locating = None
            self.cursor = r.header.cursor or None
            return

    def _subscribe(self) -> None:
        req = pb.EventsRequest(filter=self.filter)
        _opt(req, cursor=self.cursor, progress_ms=self._progress_ms, buffer=self._buffer)
        self._call = self._b._stub.Events(req, metadata=self._b._metadata)
        self.subscriptions += 1

    def _drop(self) -> None:
        if self._call is not None:
            self._call.cancel()
            self._call = None

    async def _again(self, err: BoardError) -> None:
        """The subscription ended without a ``gap``: subscribe again after a backoff, or raise."""
        self._drop()
        if not self._resume or self._closed or self._b._closed:
            raise err
        await asyncio.sleep(_backoff(self._failures))
        self._failures += 1

    def __aiter__(self) -> AsyncIterator[events_pb2.Event]:
        return self

    async def __anext__(self) -> events_pb2.Event:
        while True:
            if self._closed:
                raise StopAsyncIteration
            if self._call is None:
                if self._unplaced:
                    await self._located()
                    self._unplaced = False
                self._subscribe()
            try:
                r = await asyncio.wait_for(self._call.read(), timeout=self._idle)
            except asyncio.TimeoutError:
                await self._again(BoardConnectionError("the event stream went silent"))
                continue
            except grpc.RpcError as e:
                if self._closed:
                    raise StopAsyncIteration from None
                err = W.error_of(e)
                if not _no_answer(err):
                    self._drop()
                    raise err from None
                await self._again(err)
                continue
            if r is grpc.aio.EOF:
                await self._again(BoardConnectionError("the event stream ended"))
                continue
            which = r.WhichOneof("response")
            if which == "event":
                self._failures = 0
                self.cursor = r.event.cursor
                return r.event  # type: ignore[no-any-return]
            if which == "started":
                self.cursor = r.started.cursor
            elif which == "progress":
                self._failures = 0
                self.cursor = r.progress.cursor
            elif which == "gap":
                self.cursor = r.gap.resume_from
                self._drop()
                if not self._resume:
                    raise BoardConnectionError(f"the event stream fell behind ({r.gap.reason or 'gap'})")

    async def aclose(self) -> None:
        """End the stream."""
        self._closed = True
        if self._locating:
            self._locating.cancel()
        self._drop()

    async def __aenter__(self) -> "EventStream":
        return self

    async def __aexit__(self, *exc: Any) -> None:
        await self.aclose()

