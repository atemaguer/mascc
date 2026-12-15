"""The asyncio API: ``await open_async(...)``, ``AsyncMascc``, ``AsyncTransaction``. The same operations, types,
errors and behaviour as the synchronous API (``mascc.open``), on ``grpc.aio``.

    import asyncio, mascc
    from mascc.aio import open_async

    async def main():
        async with await open_async("/path/to/repo") as m:
            txn = await m.begin("/path/to/repo-wt-a", agent="planner-3")
            await txn.observe(mascc.ReadObservation("src/app.py"))
            print(m.format(await txn.invalidations()))

    asyncio.run(main())

Listeners (``on_invalidate``, ``on_event``, ``on_error``) may be plain functions or coroutine functions; they run
on the event loop, one at a time, in event order. Use one ``AsyncMascc`` from one event loop.
"""

from __future__ import annotations

import asyncio
import inspect
import itertools
import os
import sys
import time
from typing import Any, Awaitable, Callable, Dict, List, Mapping, Optional, Sequence, Tuple, Union

import grpc
import grpc.aio

from . import _protocol as P
from .state import WorkState
from ._discovery import Address, Command, Location, address_of, joined_at, locate, mascc_command, no_server, remote_of, spawn_server
from ._events import EVENT_KINDS, AsyncEventStream, events_request
from ._format import format_warnings
from .client import CHANNEL_OPTIONS, METHODS, Options, PathLike, WorkspaceRef, _Lost, _NotSent, failure, publish_request, stub_of
from .errors import CompactedError, ErrorCode, MasccConnectionError, MasccError
from .types import (
    AbortResult,
    Finding,
    Hello,
    HookResult,
    WarningFilter,
    LandResult,
    Lease,
    LeaseGrant,
    LeaseKeepalive,
    LeaseRevoke,
    ObserveResult,
    Observation,
    PrepareResult,
    PolicyReload,
    ServerStatus,
    SyncResult,
    TxnHandle,
    UncommittedRead,
    Warning,
    Warnings,
    WatchEvent,
    Workspace,
    is_workspace_id,
)
from .v1 import mascc_pb2 as pb

__all__ = ["open_async", "AsyncMascc", "AsyncTransaction", "AsyncWorkspaces"]

InvalidateFn = Callable[[Warning, "AsyncTransaction"], Union[None, Awaitable[None]]]
EventFn = Callable[[WatchEvent], Union[None, Awaitable[None]]]
ErrorFn = Callable[[BaseException], Union[None, Awaitable[None]]]


def _closed() -> MasccError:
    return MasccError(ErrorCode.CLOSED, "this mascc instance is closed")


def _cancelling() -> bool:
    """Whether the current task was asked to stop (Python 3.11+ says; before, a cancellation is not told apart from a
    call cancelled by its channel's closing)."""
    t = asyncio.current_task()
    return bool(t is not None and hasattr(t, "cancelling") and t.cancelling())


class _AsyncConnection:
    """A ``grpc.aio`` channel to the server and what its ``Open`` answered."""

    def __init__(self, address: Address, metadata: Tuple[Tuple[str, Any], ...], on_lost: Callable[["_AsyncConnection"], None]) -> None:
        if address.is_tcp:
            self.channel = grpc.aio.secure_channel(address.target(), address.credentials(), options=CHANNEL_OPTIONS)
        else:
            self.channel = grpc.aio.insecure_channel(address.target(), options=CHANNEL_OPTIONS)
        self.stub = stub_of(self.channel)
        self.metadata = metadata + address.metadata()
        self._on_lost = on_lost
        self.alive = True
        self.hello: Optional[Hello] = None
        self._closing: Optional["asyncio.Task[None]"] = None
        self._monitor = asyncio.get_running_loop().create_task(self._watch_state())

    async def _watch_state(self) -> None:
        """See ``client._Connection``: a connection that was ready and is no longer is lost."""
        ready = False
        state = self.channel.get_state(try_to_connect=False)
        try:
            while self.alive:
                if state == grpc.ChannelConnectivity.READY:
                    ready = True
                elif state == grpc.ChannelConnectivity.SHUTDOWN:
                    return
                elif ready:
                    self.lost(close=False)
                    return
                await self.channel.wait_for_state_change(state)
                state = self.channel.get_state(try_to_connect=False)
        except (asyncio.CancelledError, Exception):
            return

    async def call(self, op: str, req: Any, timeout: Optional[float] = None) -> Any:
        if not self.alive:
            raise _NotSent("the connection to mascc serve is closed")
        try:
            return await getattr(self.stub, METHODS[op])(req, metadata=self.metadata, timeout=timeout)
        except grpc.RpcError as e:
            raise failure(self, op, e) from None
        except asyncio.CancelledError:
            # grpc.aio cancels the calls in flight when the channel closes, and awaiting one then raises
            # CancelledError: here, that is the connection lost (it closes its channel), not the caller's task
            # cancelled. Raised as is, it would end the task that made the call (the dispatcher, for good).
            if self.alive or _cancelling():
                raise
            raise _Lost(f"the connection to mascc serve was lost during `{op}`") from None

    def lost(self, close: bool = True) -> None:
        """See ``client._Connection.lost``."""
        if not self.alive:
            return
        self.alive = False
        self._on_lost(self)
        self._closing = asyncio.get_running_loop().create_task(self._close_channel(0.0 if close else 5.0))

    async def _close_channel(self, after: float = 0.0) -> None:
        try:
            if after:
                await asyncio.sleep(after)
            await self.channel.close()
        except (asyncio.CancelledError, Exception):
            pass

    async def close(self) -> None:
        self.alive = False
        if not self._monitor.done():
            self._monitor.cancel()
        if self._closing is not None and not self._closing.done():
            self._closing.cancel()
        await self._close_channel()


class _AsyncWatch:
    __slots__ = ("call", "conn", "id", "task")

    def __init__(self, call: Any, conn: _AsyncConnection) -> None:
        self.call = call
        self.conn = conn
        self.id: Optional[str] = None
        self.task: Optional["asyncio.Task[None]"] = None


async def open_async(
    repo_dir: PathLike,
    *,
    policy: Optional[Mapping[str, Any]] = None,
    policy_files: bool = True,
    create: bool = True,
    mascc: Command = None,
    auto_start: bool = True,
    lease_ttl: Optional[float] = 60.0,
    start_timeout: float = 5.0,
    hello_timeout: float = 2.0,
    signals: Optional[WarningFilter] = None,
    server: Optional[str] = None,
    token: Optional[str] = None,
    ca: Optional[str] = None,
) -> "AsyncMascc":
    """``mascc.open`` for asyncio: the same options and errors."""
    remote = remote_of(os.fspath(repo_dir), server, token, ca)
    o = Options(
        policy=policy,
        policy_files=policy_files,
        create=create,
        mascc=mascc,
        auto_start=auto_start,
        lease_ttl=lease_ttl,
        start_timeout=start_timeout,
        hello_timeout=hello_timeout,
        remote=remote,
        signals=signals,
    )
    cmd = mascc_command(o.mascc)
    loop = asyncio.get_running_loop()
    if remote is not None:
        loc = Location(repo=os.path.abspath(os.fspath(repo_dir)), state_dir="", socket="")
    else:
        loc = await loop.run_in_executor(None, locate, cmd, os.fspath(repo_dir), o.create)
    m = AsyncMascc(cmd, loc, o)
    try:
        await m._ensure_conn()  # Open checks the options, the policy included
    except BaseException:
        await m.close()
        raise
    return m


class AsyncMascc:
    """``Mascc`` for asyncio. Make one with ``await open_async(...)``; close it with ``await m.close()`` or
    ``async with``."""

    def __init__(self, cmd: List[str], loc: Location, options: Options) -> None:
        self._cmd = cmd
        self._loc = loc
        self._o = options
        self._address = options.remote.address if options.remote is not None else address_of(loc)
        self._options_msg = P.options_message(None if options.remote is not None else loc.repo, options.policy, options.policy_files)
        self._metadata = P.options_metadata(self._options_msg)
        self._closed = False
        self._conn: Optional[_AsyncConnection] = None
        self._conn_lock = asyncio.Lock()
        self._connected_once = False
        self._txns: List[AsyncTransaction] = []
        self._next_listener = itertools.count(1)
        self._invalidate: Dict[int, InvalidateFn] = {}
        self._event: Dict[int, EventFn] = {}
        self._error: Dict[int, ErrorFn] = {}
        self._streams: "set[AsyncEventStream]" = set()
        self._on_streams: Dict[int, Tuple[AsyncEventStream, "asyncio.Task[None]"]] = {}
        self._leases: Dict[str, int] = {}
        self._watch: Optional[_AsyncWatch] = None
        # The newest revision the watch has seen (None: never watched; then the first watch starts at the store's
        # revision when the server gets the request).
        self._cursor: Optional[int] = None
        self._events: "asyncio.Queue[Optional[Tuple[str, Any]]]" = asyncio.Queue()
        self._wake = asyncio.Event()
        loop = asyncio.get_running_loop()
        self._dispatcher = loop.create_task(self._dispatch_loop())
        self._supervisor = loop.create_task(self._supervise())

    # ------------------------------------------------ public

    @property
    def state_dir(self) -> str:
        return self._loc.state_dir

    @property
    def socket_path(self) -> str:
        return self._loc.socket

    @property
    def server(self) -> Optional[Hello]:
        c = self._conn
        return c.hello if c is not None else None

    @property
    def workspaces(self) -> "AsyncWorkspaces":
        """See ``Mascc.workspaces``."""
        return AsyncWorkspaces(self)

    async def begin(self, workspace: WorkspaceRef, *, agent: Optional[str] = None, task: Optional[str] = None, session: Optional[str] = None, owner: Optional[str] = None) -> "AsyncTransaction":
        """See ``Mascc.begin``."""
        clone: Optional[str] = None
        if self._address.is_tcp and not isinstance(workspace, Workspace) and not (isinstance(workspace, str) and is_workspace_id(workspace)):
            j = joined_at(os.fspath(workspace))
            if j is None:
                raise MasccError(ErrorCode.NOT_A_WORKSPACE, f"{os.path.abspath(os.fspath(workspace))} is not a clone joined to a coordinator on another machine (mascc workspace join)")
            workspace, clone = j.workspace_id, j.root
        req = P.begin_request(workspace, agent, task, session, owner)
        h = P.decode_begin(await self._call("begin", lambda: req))
        t = AsyncTransaction(self, h)
        t._clone = clone
        self._txns.append(t)
        await self._ensure_lease(h.session)
        if self._invalidate:
            self._events.put_nowait(("refresh", t))
        return t

    async def on_invalidate(self, fn: InvalidateFn) -> int:
        """See ``Mascc.on_invalidate``; ``fn`` may be a coroutine function. (A coroutine here: it starts the watch.)"""
        h = await self._add(self._invalidate, fn)
        self._events.put_nowait(("refresh", None))
        return h

    async def on_event(self, fn: EventFn) -> int:
        """See ``Mascc.on_event``."""
        return await self._add(self._event, fn)

    def events(
        self,
        *,
        since: Optional[int] = None,
        kinds: Optional[Sequence[str]] = None,
        also: Optional[Sequence[str]] = None,
        txn: Optional[int] = None,
        task: Optional[str] = None,
        owner: Optional[str] = None,
        workspace: Optional[str] = None,
        attention: Optional[str] = None,
        coalesce_ms: Optional[int] = None,
        buffer: Optional[int] = None,
        as_user: Optional[str] = None,
        resume: bool = True,
    ) -> AsyncEventStream:
        """See ``Mascc.events``: ``async for e in m.events(kinds=["landed"])``."""
        if self._closed:
            raise _closed()

        def request(frm: Optional[int]) -> Any:
            return events_request(frm, kinds, txn, task, owner, workspace, attention, coalesce_ms, buffer, as_user, also)

        st = AsyncEventStream(self._ensure_conn, failure, request, since, resume, lambda: not self._closed)
        self._streams.add(st)
        return st

    def on(self, kind: str, fn: Callable[[Dict[str, Any]], Any]) -> int:
        """See ``Mascc.on``; ``fn`` may be a coroutine function. Returns a handle for ``off``."""
        if kind not in EVENT_KINDS:
            raise MasccError(ErrorCode.INVALID, f"no event kind {kind!r}: the kinds are {', '.join(EVENT_KINDS)}")
        st = self.events(kinds=[kind])

        async def run() -> None:
            try:
                async for e in st:
                    if e.get("kind") == kind:
                        r = fn(e)
                        if inspect.isawaitable(r):
                            await r
            except MasccError as err:
                for f in list(self._error.values()):
                    f(err)

        h = next(self._next_listener)
        self._on_streams[h] = (st, asyncio.ensure_future(run()))
        return h

    def on_error(self, fn: ErrorFn) -> int:
        """See ``Mascc.on_error``."""
        h = next(self._next_listener)
        self._error[h] = fn
        return h

    async def off(self, handle: int) -> bool:
        on = self._on_streams.pop(handle, None)
        if on is not None:
            on[0].close()
            on[1].cancel()
            return True
        found = any(d.pop(handle, None) is not None for d in (self._invalidate, self._event, self._error))
        if found and not self._invalidate and not self._event:
            self._stop_watch()
        return found

    async def hook(self, payload: Dict[str, Any], *, agent: Optional[str] = None, owner: Optional[str] = None, task: Optional[str] = None, workspace: Optional[str] = None, sync: Optional[str] = None, harness: Optional[str] = None, cwd: Optional[str] = None) -> HookResult:
        """See ``Mascc.hook``."""
        req = P.hook_request(payload, agent=agent, owner=owner, task=task, workspace=workspace, sync=sync, harness=harness, cwd=cwd)
        return P.decode_hook(await self._call("hook", lambda: req))

    async def end_turn(self, cwd: str, session: str, *, agent: Optional[str] = None, owner: Optional[str] = None, harness: Optional[str] = None) -> HookResult:
        """See ``Mascc.end_turn``."""
        payload = {"hook_event_name": "Stop", "session_id": session, "cwd": os.path.abspath(cwd), "stop_hook_active": False}
        return await self.hook(payload, agent=agent, owner=owner, harness=harness, cwd=cwd)

    async def revision(self) -> int:
        r = await self._call("revision", pb.RevisionRequest)
        return int(r.header.revision)

    async def reload_policy(self) -> PolicyReload:
        """``Mascc.reload_policy``: the policy files read now, and what changed."""
        return P.decode_reload_policy(await self._call("reload_policy", pb.ReloadPolicyRequest))

    async def state(self, work: Optional[str] = None, level: Optional[str] = None, as_user: Optional[str] = None) -> List[WorkState]:
        """See ``Mascc.state``: where works stand against their target, one JSON-form dict per work."""
        return P.decode_state(await self._call("state", lambda: P.state_request(work, level, as_user)))

    async def status(self) -> ServerStatus:
        return P.decode_status(await self._call("status", pb.StatusRequest))

    async def lease_grant(self, session: str, ttl: Optional[float] = None) -> LeaseGrant:
        return P.decode_lease_grant(await self._call("lease_grant", lambda: P.lease_grant_request(session, ttl)))

    async def lease_keepalive(self, lease: int) -> LeaseKeepalive:
        return P.decode_lease_keepalive(await self._call("lease_keepalive", lambda: pb.LeaseKeepAliveRequest(lease=lease)))

    async def lease_revoke(self, lease: int) -> LeaseRevoke:
        for s, i in list(self._leases.items()):
            if i == lease:
                del self._leases[s]
        return P.decode_lease_revoke(await self._call("lease_revoke", lambda: pb.LeaseRevokeRequest(lease=lease)))

    def format(self, warnings: Warnings) -> str:
        return format_warnings(warnings)

    async def close(self) -> None:
        """See ``Mascc.close``: revokes the leases this ``AsyncMascc`` granted, then closes."""
        if self._closed:
            return
        leases = list(self._leases.values())
        self._leases.clear()
        c = self._conn
        if c is not None and c.alive:
            for lease in leases:
                try:
                    await c.call("lease_revoke", pb.LeaseRevokeRequest(lease=lease), timeout=self._o.hello_timeout)
                except MasccError:
                    pass  # expired already, or the server is gone: nothing to revoke
        self._closed = True
        self._invalidate.clear()
        self._event.clear()
        self._error.clear()
        for st in self._streams:
            st.close()
        for _, task in self._on_streams.values():
            task.cancel()
        self._streams.clear()
        self._on_streams.clear()
        self._stop_watch()
        self._wake.set()
        self._events.put_nowait(None)
        c, self._conn = self._conn, None
        if c is not None:
            await c.close()
        me = asyncio.current_task()
        for t in (self._dispatcher, self._supervisor):
            if t is not me and not t.done():
                t.cancel()
                try:
                    await t
                except (asyncio.CancelledError, Exception):
                    pass
        self._address.release()

    async def __aenter__(self) -> "AsyncMascc":
        return self

    async def __aexit__(self, *exc: Any) -> None:
        await self.close()

    def __repr__(self) -> str:
        return f"AsyncMascc({self._loc.repo!r}, closed={self._closed})"

    # ------------------------------------------------ connection

    async def _try_connect(self) -> Optional[_AsyncConnection]:
        c = _AsyncConnection(self._address, self._metadata, self._on_lost)
        try:
            r = await c.call("open", pb.OpenRequest(options=self._options_msg), timeout=self._o.hello_timeout)
        except MasccConnectionError:
            await c.close()
            return None
        except BaseException:
            await c.close()
            raise
        c.hello = P.decode_open(r)
        return c

    async def _connect_new(self) -> _AsyncConnection:
        c = await self._try_connect()
        if c is not None:
            return c
        if not self._o.auto_start or self._address.is_tcp:
            if self._address.is_tcp:
                raise MasccConnectionError(f"the coordinator at {self._address.target()} does not answer (a client never starts a coordinator on another machine)")
            raise no_server(self._address.path)
        spawned = spawn_server(self._cmd, self._loc.repo)
        deadline = time.monotonic() + self._o.start_timeout
        try:
            while True:
                c = await self._try_connect()
                if c is not None:
                    return c
                if spawned.exited() is not None:
                    if not spawned.another_serves():
                        raise spawned.failure(self._address.path)
                    # It found the store served, yet nothing answers: a server that just died (killed, say) whose
                    # lock outlived it a moment. Start one again.
                    spawned.release()
                    spawned = spawn_server(self._cmd, self._loc.repo)
                if time.monotonic() > deadline:
                    raise MasccConnectionError(
                        f"mascc serve did not answer at {self._address.path} within {self._o.start_timeout} s {spawned.stderr()}".rstrip()
                    )
                await asyncio.sleep(0.05)
        finally:
            spawned.release()

    async def _ensure_conn(self) -> _AsyncConnection:
        if self._closed:
            raise _closed()
        c = self._conn
        if c is not None and c.alive and not self._conn_lock.locked():
            return c
        async with self._conn_lock:
            if self._closed:
                raise _closed()
            c = self._conn
            if c is not None and c.alive:
                return c
            c = await self._connect_new()
            if self._closed:
                await c.close()
                raise _closed()
            again = self._connected_once
            if again:
                try:
                    await self._restore_leases(c)
                except BaseException:
                    await c.close()
                    raise
            # See ``Mascc._ensure_conn``: current before the watch resumes on it (the lock, which the quick path
            # above also respects, keeps the other callers out until the watch is there).
            self._conn = c
            self._connected_once = True
            if again and (self._invalidate or self._event):
                try:
                    await self._start_watch(c)
                except BaseException:
                    await c.close()
                    raise
            return c

    async def _restore_leases(self, c: _AsyncConnection) -> None:
        """See ``Mascc._restore_leases``."""
        for session, lease in list(self._leases.items()):
            try:
                await c.call("lease_keepalive", pb.LeaseKeepAliveRequest(lease=lease))
            except MasccError as e:
                if e.code != ErrorCode.LEASE_EXPIRED:
                    raise
                g = P.decode_lease_grant(await c.call("lease_grant", P.lease_grant_request(session, self._o.lease_ttl)))
                if session in self._leases:
                    self._leases[session] = g.lease

    def _on_lost(self, c: _AsyncConnection) -> None:
        if not self._closed:
            self._wake.set()

    async def _call(self, op: str, request: Callable[[], Any], timeout: Optional[float] = None) -> Any:
        """See ``Mascc._call``."""
        for attempt in (0, 1):
            c = await self._ensure_conn()
            try:
                return await c.call(op, request(), timeout)
            except _NotSent:
                if self._closed:
                    raise _closed() from None
                if attempt == 0:
                    continue
                raise
            except _Lost:
                if self._closed:
                    raise _closed() from None
                if attempt == 0 and op in P.RETRIED_OPS:
                    continue
                raise
        raise AssertionError("unreachable")

    # ------------------------------------------------ leases

    async def _ensure_lease(self, session: str) -> None:
        if self._o.lease_ttl is None or session in self._leases:
            return
        g = P.decode_lease_grant(await self._call("lease_grant", lambda: P.lease_grant_request(session, self._o.lease_ttl)))
        self._leases.setdefault(session, g.lease)
        self._wake.set()

    async def _keepalive(self) -> None:
        for session in list(self._leases):
            sent = self._leases.get(session)
            if sent is None:
                continue  # revoked meanwhile
            try:
                await self._call("lease_keepalive", lambda: pb.LeaseKeepAliveRequest(lease=sent))
            except MasccError as e:
                if self._closed:
                    return
                if e.code == ErrorCode.LEASE_EXPIRED:
                    # Grant it again, unless the session's lease was revoked or replaced while the keepalive was on
                    # its way.
                    if self._leases.get(session) != sent:
                        continue
                    self._leases.pop(session, None)
                    try:
                        await self._ensure_lease(session)
                    except MasccError as e2:
                        await self._report(e2)
                else:
                    await self._report(e)

    async def _supervise(self) -> None:
        next_keepalive = time.monotonic()
        backoff = 0.0
        while not self._closed:
            ttl = self._o.lease_ttl
            has_leases = bool(self._leases)
            every = max(0.05, ttl / 3) if (ttl and has_leases) else 1.0
            wait = max(0.0, min(next_keepalive - time.monotonic(), every)) if has_leases else every
            try:
                await asyncio.wait_for(self._wake.wait(), max(wait, backoff))
            except asyncio.TimeoutError:
                pass
            self._wake.clear()
            if self._closed:
                return
            c = self._conn
            if (c is None or not c.alive) and (has_leases or self._invalidate or self._event):
                try:
                    await self._ensure_conn()
                    backoff = 0.0
                except MasccError as e:
                    if self._closed:
                        return
                    await self._report(e)
                    backoff = min(max(backoff * 2, 0.25), 5.0)
                    continue
            if has_leases and time.monotonic() >= next_keepalive:
                await self._keepalive()
                next_keepalive = time.monotonic() + every

    # ------------------------------------------------ listeners and the watch

    async def _add(self, d: Dict[int, Any], fn: Any) -> int:
        if self._closed:
            raise _closed()
        h = next(self._next_listener)
        d[h] = fn
        await self._want_watch()
        return h

    async def _want_watch(self) -> None:
        """See ``Mascc._want_watch``."""
        for attempt in (0, 1):
            c = await self._ensure_conn()
            w = self._watch
            if w is not None and w.conn is c and c.alive:
                return
            try:
                await self._start_watch(c)
                return
            except (_NotSent, _Lost):
                if self._closed:
                    raise _closed() from None
                if attempt == 1:
                    raise

    async def _start_watch(self, c: _AsyncConnection) -> None:
        """See ``Mascc._start_watch``."""
        try:
            await self._open_watch(c, self._cursor)
        except CompactedError as e:
            await self._open_watch(c, e.compact_revision or 0)
            self._events.put_nowait(("refresh", None))

    async def _open_watch(self, c: _AsyncConnection, from_revision: Optional[int]) -> None:
        """Start the stream and its reader task; return once the server said ``created``, or raise its error."""
        call = c.stub.Watch(P.watch_request(from_revision, self._o.signals), metadata=c.metadata)
        w = _AsyncWatch(call, c)
        ready: "asyncio.Future[None]" = asyncio.get_running_loop().create_future()
        w.task = asyncio.get_running_loop().create_task(self._read_watch(w, ready))
        try:
            await asyncio.wait_for(asyncio.shield(ready), max(10.0, 5 * self._o.hello_timeout))
        except asyncio.TimeoutError:
            call.cancel()
            raise MasccConnectionError("mascc serve did not answer `watch` in time") from None

    async def _read_watch(self, w: _AsyncWatch, ready: "asyncio.Future[None]") -> None:
        started = False
        try:
            async for resp in w.call:
                kind = resp.WhichOneof("kind")
                if kind == "created":
                    w.id = resp.created.watch_id
                    old, self._watch = self._watch, w
                    frm = int(resp.created.from_revision)
                    if self._cursor is None or frm > self._cursor:
                        self._cursor = frm
                    if old is not None and old is not w:
                        old.call.cancel()
                    started = True
                    ready.set_result(None)
                elif kind == "event":
                    rev = int(resp.event.revision)
                    if self._cursor is None or rev > self._cursor:
                        self._cursor = rev
                    self._events.put_nowait(("event", P.watch_event_json(resp.event, w.id)))
                elif kind == "compacted":
                    self._forget_watch(w)
                    cr = int(resp.compacted.compact_revision)
                    self._cursor = max(self._cursor or 0, cr)
                    self._events.put_nowait(("event", P.compacted_event(cr, int(resp.header.revision), w.id)))
                    return
        except asyncio.CancelledError:
            if not ready.done():
                ready.set_exception(MasccConnectionError("the watch was cancelled before it started"))
            return
        except grpc.RpcError as e:
            if not started:
                if not ready.done():
                    ready.set_exception(failure(w.conn, "watch", e))
                return
            if e.code() != grpc.StatusCode.CANCELLED and self._forget_watch(w) and not self._closed:
                w.conn.lost()
            return
        finally:
            if not ready.done():
                ready.set_exception(MasccConnectionError("mascc serve ended the watch before it started"))
        if self._forget_watch(w) and not self._closed:
            w.conn.lost()

    def _forget_watch(self, w: _AsyncWatch) -> bool:
        if self._watch is w:
            self._watch = None
            return True
        return False

    def _stop_watch(self) -> None:
        w, self._watch = self._watch, None
        if w is not None:
            w.call.cancel()

    async def _dispatch_loop(self) -> None:
        while True:
            item = await self._events.get()
            if item is None:
                return
            batch = [item]
            while not self._events.empty():
                nxt = self._events.get_nowait()
                if nxt is None:
                    return
                batch.append(nxt)
            try:
                await self._dispatch(batch)
            except asyncio.CancelledError:
                raise
            except BaseException as e:
                if not self._closed:
                    await self._report(e)

    async def _dispatch(self, batch: List[Tuple[str, Any]]) -> None:
        fetch: List[AsyncTransaction] = []
        all_txns = False
        events: List[WatchEvent] = []
        txns = list(self._txns)
        for kind, payload in batch:
            if kind == "refresh":
                if payload is None:
                    all_txns = True
                elif payload not in fetch:
                    fetch.append(payload)
                continue
            ev = P.decode_watch_event(payload)
            events.append(ev)
            if ev.event == "compacted":
                all_txns = True
                if (self._invalidate or self._event) and not self._closed:
                    try:
                        await self._want_watch()
                    except MasccError as e:
                        await self._report(e)
                continue
            if ev.event == "invalidate":
                for t in txns:
                    if t not in fetch and P.is_for(ev, t._handle, t._id):
                        fetch.append(t)
        for ev in events:
            for efn in list(self._event.values()):
                await self._safely(efn, ev)
        if all_txns:
            fetch = txns
        if not fetch or not self._invalidate:
            return
        for t in fetch:
            if self._closed:
                return
            try:
                ws = await t.invalidations()
            except MasccError as e:
                if not self._closed:
                    await self._report(e)
                continue
            for w in ws:
                for ifn in list(self._invalidate.values()):
                    await self._safely(ifn, w, t)

    async def _safely(self, fn: Callable[..., Any], *args: Any) -> None:
        try:
            r = fn(*args)
            if inspect.isawaitable(r):
                await r
        except asyncio.CancelledError:
            raise
        except Exception as e:
            await self._report(e)

    async def _report(self, e: BaseException) -> bool:
        fns = list(self._error.values())
        for fn in fns:
            try:
                r = fn(e)
                if inspect.isawaitable(r):
                    await r
            except Exception as e2:
                print(f"mascc: an on_error listener failed: {e2!r}", file=sys.stderr)
        if not fns:
            print(f"mascc: {e}", file=sys.stderr)
        return bool(fns)


class AsyncWorkspaces:
    """``Workspaces`` for asyncio: the same methods, as coroutines."""

    def __init__(self, m: AsyncMascc) -> None:
        self._m = m

    async def register(self, kind: str, locator: str, owner: Optional[str] = None) -> Workspace:
        """See ``Workspaces.register``."""
        req = P.register_workspace_request(kind, locator, owner)
        return P.decode_workspace(await self._m._call("register_workspace", lambda: req))

    async def list(self, kind: Optional[str] = None) -> List[Workspace]:
        """See ``Workspaces.list``."""
        req = P.list_workspaces_request(kind)
        return P.decode_list_workspaces(await self._m._call("list_workspaces", lambda: req))


class AsyncTransaction:
    """``Transaction`` for asyncio: the same methods, as coroutines."""

    def __init__(self, m: AsyncMascc, h: TxnHandle) -> None:
        self._m = m
        self._handle = h
        self._id: Optional[int] = h.id
        # A clone of this machine on a coordinator on another machine: its root (it publishes before reads of it).
        self._clone: Optional[str] = None

    @property
    def workspace_id(self) -> str:
        return self._handle.workspace_id

    @property
    def session(self) -> str:
        return self._handle.session

    @property
    def agent(self) -> Optional[str]:
        return self._handle.agent

    @property
    def task(self) -> Optional[str]:
        return self._handle.task

    @property
    def id(self) -> Optional[int]:
        return self._id

    def __repr__(self) -> str:
        return f"AsyncTransaction(workspace_id={self.workspace_id!r}, session={self.session!r}, id={self._id})"

    def _txn(self) -> Any:
        return P.handle_message(self._handle, self._id)

    def _handle_now(self) -> TxnHandle:
        h = self._handle
        if h.id == self._id:
            return h
        return TxnHandle(workspace_id=h.workspace_id, session=h.session, id=self._id, agent=h.agent, task=h.task)

    async def lease(self) -> Optional[Lease]:
        return P.decode_lease(await self._m._call("lease", lambda: pb.TxnLeaseRequest(txn=self._txn())))

    async def _publish(self) -> None:
        """See ``Transaction._publish``."""
        clone = self._clone
        if clone is None:
            return
        req = await asyncio.get_running_loop().run_in_executor(None, publish_request, self.workspace_id, clone)
        if req is None:
            return
        try:
            await self._m._call("publish", lambda: req)
        except MasccError:
            pass

    async def observe(self, o: Union[Observation, Mapping[str, Any]]) -> ObserveResult:
        obs = P.observation_message(o)
        await self._publish()
        r, sync_error = P.decode_observe(await self._m._call("observe", lambda: pb.ObserveRequest(txn=self._txn(), observation=obs)))
        if r.txn is not None:
            self._id = r.txn
        if sync_error is not None and not await self._m._report(sync_error):
            raise sync_error
        return r

    async def invalidations(self, *, filter: Optional[WarningFilter] = None, digest: bool = False, silent: bool = False) -> Warnings:  # noqa: A002
        return P.decode_invalidations(await self._m._call("invalidations", lambda: P.invalidations_request(self._txn(), filter if filter is not None else self._m._o.signals, digest, silent)))

    async def read(self, target: str, isolation: str = P.READ_UNCOMMITTED) -> UncommittedRead:
        return P.decode_read(await self._m._call("read", lambda: P.read_request(self._handle_now(), target, isolation)))

    async def sync(self) -> SyncResult:
        return P.decode_sync(await self._m._call("sync", lambda: pb.SyncRequest(txn=self._txn())))

    async def validate(self, *, target: Optional[str] = None, live: bool = False) -> List[Finding]:
        await self._publish()
        return P.decode_validate(await self._m._call("validate", lambda: P.validate_request(self._handle_now(), target, live)))

    async def commit(
        self,
        *,
        target: Optional[str] = None,
        force: bool = False,
        dry_run: bool = False,
        accept: Optional[Sequence[str]] = None,
        max_attempts: Optional[int] = None,
        no_defer: bool = False,
        expect: Optional[Mapping[str, Any]] = None,
    ) -> LandResult:
        f = P.commit_fields(target, force, dry_run, accept, max_attempts, no_defer, expect)
        await self._publish()
        return P.decode_commit(await self._m._call("commit", lambda: P.commit_request(self._handle_now(), f)))

    async def prepare(self, *, target: Optional[str] = None) -> PrepareResult:
        await self._publish()
        return P.decode_prepare(await self._m._call("prepare", lambda: P.prepare_request(self._handle_now(), target)))

    async def abort(self, *, reason: Optional[str] = None, redo: bool = False) -> AbortResult:
        return P.decode_abort(await self._m._call("abort", lambda: P.abort_request(self._handle_now(), reason, redo)))
