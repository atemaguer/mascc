"""The repository's event stream (spec/grpc.md "Events", spec/sdk.md "Events"): ``m.events(since=..., kinds=[...])``
is an iterator of dicts, the JSON form ``mascc events --json`` prints; ``m.on("landed", fn)`` is built on it.

- The ``state`` kind (a work's state, as ``m.state()`` gives it, under the key ``state``, whenever it changes) and the
  ``target-moved`` kind (a target branch moved: ``from``, ``to``, ``commits``, ``who``, a landing's ``sentence``) are
  opt-in, and so is ``peeked``: only a subscription whose ``kinds`` (or ``also``) names them gets them (``m.on("state",
  fn)`` does); one with no kinds gets the others, the default kinds, and ``also=["peeked"]`` adds one to them.

- Ordered by revision; ``stream.revision`` is the revision of the last event it gave. Subscribe again with
  ``since=stream.revision`` and you get every later event, once.
- The server holds a bounded number of events for a slow reader; past that it sends a gap and ends the stream. This
  iterator holds at most 256 unread events (then it stops reading the connection, so the server sees a slow reader),
  yields the gap (``{"kind": "gap", "resumeFrom": ...}``) and, unless ``resume=False``, subscribes again from
  ``resumeFrom``: nothing is lost. A dropped connection is resumed the same way, from the last event received.
- Without ``since``, the stream first asks the store's revision (``Revision``) and subscribes from it: every
  subscription names a revision, so a connection lost before the first event (even before ``started``) loses none of
  the events written after the server answered, at the first reconnection or any later one.
"""

from __future__ import annotations

import asyncio
import queue
import threading
import time
from typing import Any, AsyncIterator, Callable, Dict, Iterator, List, Optional, Sequence

import grpc

from . import _protocol as P
from .errors import MasccConnectionError, MasccError

Json = Dict[str, Any]

#: The kinds of event (spec/grpc.md "Events").
EVENT_KINDS = ("begun", "ended", "read", "wrote", "synced", "warned", "ready", "invalidated", "landing", "landed", "rejected", "deferred", "policy",
               "state", "target-moved", "peeked")  # the last three opt-in: sent only to a subscription whose kinds name them

#: Unread events past which the iterator stops reading the connection.
HIGH = 256


def events_request(
    since: Optional[int],
    kinds: Optional[Sequence[str]],
    txn: Optional[int],
    task: Optional[str],
    owner: Optional[str],
    workspace: Optional[str],
    attention: Optional[str],
    coalesce_ms: Optional[int],
    buffer: Optional[int],
    as_user: Optional[str],
    also: Optional[Sequence[str]] = None,
) -> Any:
    from .v1 import events_pb2

    r = events_pb2.EventsRequest(kinds=list(kinds or []), also=list(also or []))
    for name, v in (("since", since), ("txn", txn), ("task", task), ("owner", owner), ("workspace", workspace), ("attention", attention),
                    ("coalesce_ms", coalesce_ms), ("buffer", buffer), ("as_user", as_user)):
        if v is not None:
            setattr(r, name, v)
    return r


def _opt(m: Any, name: str) -> Any:
    return getattr(m, name) if m.HasField(name) else None


def event_json(e: Any) -> Json:
    """An ``Event`` message as its JSON form (the one ``mascc events --json`` prints)."""
    from google.protobuf import json_format

    out: Json = {"revision": int(e.revision), "kind": e.kind, "ts": int(e.ts), "work": None}
    if e.HasField("work"):
        w = e.work
        out["work"] = {
            "txn": int(w.txn), "session": _opt(w, "session"), "agent": _opt(w, "agent"), "owner": w.owner, "workspace": w.workspace,
            "workspaceName": _opt(w, "workspace_name"), "branch": _opt(w, "branch"), "task": _opt(w, "task"),
        }
    if e.HasField("fields"):
        fields = json_format.MessageToDict(e.fields)
        if e.kind in ("state", "target-moved", "peeked"):
            fields = P.whole_numbers(fields)
        out.update(fields)
    body = e.WhichOneof("body")
    if body == "attention":
        a = e.attention
        files: List[Json] = []
        for f in a.files:
            t: Json = {"path": f.path, "lines": None if f.whole else [[int(x.start), int(x.end)] for x in f.lines]}
            if f.symbols:
                t["symbols"] = list(f.symbols)
            files.append(t)
        out.update({"files": files, "calls": int(a.calls), "fromRevision": int(a.from_revision)})
    elif body == "warned":
        x = e.warned
        out["warning"] = {
            "id": int(x.id), "kind": x.kind, "severity": x.severity, "path": _opt(x, "path"), "sentence": x.sentence, "session": x.session,
            "sourceTxn": _opt(x, "source_txn"),
            "finding": json_format.MessageToDict(x.finding) if x.HasField("finding") else None,
            "envelope": json_format.MessageToDict(x.envelope) if x.HasField("envelope") else None,
        }
    elif body == "outcome":
        o = e.outcome
        out.update({
            "result": o.result, "target": o.target, "candidate": _opt(o, "candidate"), "files": list(o.files),
            "checks": [{"command": c.command, "source": c.source, "ok": c.ok, "ms": int(c.ms)} for c in o.checks],
            "summary": o.summary, "findings": [{"kind": f.kind, "severity": f.severity, "path": _opt(f, "path"), "message": f.message} for f in o.findings],
            "reason": _opt(o, "reason"), "targetTip": _opt(o, "target_tip"),
        })
    return out


def gap_json(resume_from: int, reason: str) -> Json:
    return {"revision": resume_from, "kind": "gap", "ts": int(time.time() * 1000), "work": None, "resumeFrom": resume_from, "reason": reason}


_END = object()


class EventStream:
    """An event subscription: ``for e in stream`` (blocks for the next event), ``stream.get(timeout)``,
    ``stream.close()`` (or ``with``). Use ``m.events()``."""

    def __init__(self, connect: Callable[[], Any], failure: Callable[[Any, str, grpc.RpcError], MasccError], request: Callable[[Optional[int]], Any],
                 since: Optional[int], resume: bool, live: Callable[[], bool]) -> None:
        self._connect = connect
        self._failure = failure
        self._request = request
        self._resume = resume
        self._live = live
        #: The revision of the last event this stream gave (where ``since`` resumes); -1 before the server said.
        self.revision: int = since if since is not None else -1
        #: The user the stream is for, once the server said it.
        self.user: Optional[str] = None
        self._received = self.revision
        self._q: "queue.Queue[Any]" = queue.Queue(maxsize=HIGH)
        self._closed = False
        self._call: Any = None
        self._lock = threading.Lock()
        self._started = threading.Event()
        threading.Thread(target=self._run, args=(since,), name="mascc-events", daemon=True).start()

    # ------------------------------------------------ the consumer's side

    def __iter__(self) -> Iterator[Json]:
        return self

    def __next__(self) -> Json:
        e = self.get(None)
        if e is None:
            raise StopIteration
        return e

    def get(self, timeout: Optional[float] = None) -> Optional[Json]:
        """The next event; None when the stream ended, or when ``timeout`` (seconds) passed. Raises the stream's
        error (``invalid``: an unknown kind or attention)."""
        if self._closed and self._q.empty():
            return None
        try:
            item = self._q.get(timeout=timeout)
        except queue.Empty:
            return None
        if item is _END:
            self._closed = True
            return None
        if isinstance(item, BaseException):
            self._closed = True
            raise item
        if item.get("kind") != "gap":
            self.revision = max(self.revision, int(item["revision"]))
        return item  # type: ignore[no-any-return]

    def close(self) -> None:
        with self._lock:
            self._closed = True
            call, self._call = self._call, None
        if call is not None:
            call.cancel()
        # Unblock a reader that waits for room.
        try:
            while True:
                self._q.get_nowait()
        except queue.Empty:
            pass
        try:
            self._q.put_nowait(_END)
        except queue.Full:
            pass

    def __enter__(self) -> "EventStream":
        return self

    def __exit__(self, *exc: Any) -> None:
        self.close()

    # ------------------------------------------------ the reader thread

    def _locate(self, c: Any) -> int:
        from .v1 import mascc_pb2

        r = int(c.stub.Revision(mascc_pb2.RevisionRequest(), metadata=c.metadata, timeout=10).header.revision)
        self._received = max(self._received, r)
        if self.revision < 0:
            self.revision = r
        return r

    def _put(self, item: Any) -> bool:
        """Queue an item (waiting for room: the connection is not read meanwhile); False once closed."""
        while not self._closed:
            try:
                self._q.put(item, timeout=0.2)
                return True
            except queue.Full:
                continue
        return False

    def _run(self, since: Optional[int]) -> None:
        backoff = 0.1
        while not self._closed and self._live():
            try:
                c = self._connect()
            except MasccError as e:
                if self._resume and isinstance(e, MasccConnectionError):
                    time.sleep(backoff)
                    backoff = min(backoff * 2, 2.0)
                    continue
                self._put(e)
                return
            if since is None:
                # No ``since``: the store's revision first, so that every subscription names one (one without
                # starts where the store is when it arrives: a drop before ``started`` would lose events).
                try:
                    since = self._locate(c)
                except grpc.RpcError as e:
                    err = self._failure(c, "revision", e)
                    if not isinstance(err, MasccConnectionError) or not self._resume:
                        self._put(err)
                        return
                    time.sleep(backoff)
                    backoff = min(backoff * 2, 2.0)
                    continue
            call = c.stub.Events(self._request(since if since is None or since >= 0 else None), metadata=c.metadata)
            with self._lock:
                if self._closed:
                    call.cancel()
                    return
                self._call = call
            gapped: Optional[int] = None
            try:
                for resp in call:
                    kind = resp.WhichOneof("kind")
                    if kind == "started":
                        self.user = resp.started.user
                        s = int(resp.started.since)
                        self._received = max(self._received, s)
                        if self.revision < 0:
                            self.revision = s
                        backoff = 0.1
                        self._started.set()
                    elif kind == "event":
                        ev = event_json(resp.event)
                        self._received = max(self._received, ev["revision"])
                        if not self._put(ev):
                            return
                    elif kind == "gap":
                        gapped = int(resp.gap.resume_from)
                        self._received = gapped
                        if not self._put(gap_json(gapped, resp.gap.reason)):
                            return
            except grpc.RpcError as e:
                if self._closed or e.code() == grpc.StatusCode.CANCELLED:
                    return
                err = self._failure(c, "events", e)
                if not isinstance(err, MasccConnectionError) or not self._resume:
                    self._put(err)
                    return
                time.sleep(backoff)
                backoff = min(backoff * 2, 2.0)
            if gapped is not None and not self._resume:
                self._put(_END)
                return
            if not self._resume and gapped is None and not self._closed:
                self._put(_END)
                return
            # A gap, the server's end, a dropped connection: again from the last event received.
            since = self._received


class AsyncEventStream:
    """The asyncio form: ``async for e in m.events(...)``; ``await stream.get(timeout)``; ``stream.close()``."""

    def __init__(self, connect: Callable[[], Any], failure: Callable[[Any, str, grpc.RpcError], MasccError], request: Callable[[Optional[int]], Any],
                 since: Optional[int], resume: bool, live: Callable[[], bool]) -> None:
        self._connect = connect
        self._failure = failure
        self._request = request
        self._resume = resume
        self._live = live
        self.revision: int = since if since is not None else -1
        self.user: Optional[str] = None
        self._received = self.revision
        self._q: "asyncio.Queue[Any]" = asyncio.Queue(maxsize=HIGH)
        self._closed = False
        self._task = asyncio.ensure_future(self._run(since))

    def __aiter__(self) -> AsyncIterator[Json]:
        return self

    async def __anext__(self) -> Json:
        e = await self.get(None)
        if e is None:
            raise StopAsyncIteration
        return e

    async def get(self, timeout: Optional[float] = None) -> Optional[Json]:
        if self._closed and self._q.empty():
            return None
        try:
            item = await asyncio.wait_for(self._q.get(), timeout) if timeout is not None else await self._q.get()
        except asyncio.TimeoutError:
            return None
        if item is _END:
            self._closed = True
            return None
        if isinstance(item, BaseException):
            self._closed = True
            raise item
        if item.get("kind") != "gap":
            self.revision = max(self.revision, int(item["revision"]))
        return item  # type: ignore[no-any-return]

    def close(self) -> None:
        self._closed = True
        self._task.cancel()
        try:
            self._q.put_nowait(_END)
        except asyncio.QueueFull:
            pass

    async def _run(self, since: Optional[int]) -> None:
        backoff = 0.1
        try:
            while not self._closed and self._live():
                try:
                    c = await self._connect()
                except MasccError as e:
                    if self._resume and isinstance(e, MasccConnectionError):
                        await asyncio.sleep(backoff)
                        backoff = min(backoff * 2, 2.0)
                        continue
                    await self._q.put(e)
                    return
                if since is None:
                    # As in ``EventStream._run``: the store's revision first.
                    from .v1 import mascc_pb2

                    try:
                        rr = await c.stub.Revision(mascc_pb2.RevisionRequest(), metadata=c.metadata, timeout=10)
                    except grpc.RpcError as e:
                        err = self._failure(c, "revision", e)
                        if not isinstance(err, MasccConnectionError) or not self._resume:
                            await self._q.put(err)
                            return
                        await asyncio.sleep(backoff)
                        backoff = min(backoff * 2, 2.0)
                        continue
                    since = int(rr.header.revision)
                    self._received = max(self._received, since)
                    if self.revision < 0:
                        self.revision = since
                call = c.stub.Events(self._request(since if since is None or since >= 0 else None), metadata=c.metadata)
                gapped: Optional[int] = None
                try:
                    async for resp in call:
                        kind = resp.WhichOneof("kind")
                        if kind == "started":
                            self.user = resp.started.user
                            s = int(resp.started.since)
                            self._received = max(self._received, s)
                            if self.revision < 0:
                                self.revision = s
                            backoff = 0.1
                        elif kind == "event":
                            ev = event_json(resp.event)
                            self._received = max(self._received, ev["revision"])
                            await self._q.put(ev)
                        elif kind == "gap":
                            gapped = int(resp.gap.resume_from)
                            self._received = gapped
                            await self._q.put(gap_json(gapped, resp.gap.reason))
                except grpc.RpcError as e:
                    if self._closed or e.code() == grpc.StatusCode.CANCELLED:
                        return
                    err = self._failure(c, "events", e)
                    if not isinstance(err, MasccConnectionError) or not self._resume:
                        await self._q.put(err)
                        return
                    await asyncio.sleep(backoff)
                    backoff = min(backoff * 2, 2.0)
                if not self._resume and not self._closed:
                    await self._q.put(_END)
                    return
                since = self._received
        except asyncio.CancelledError:
            pass
        finally:
            call_ = locals().get("call")
            if call_ is not None:
                call_.cancel()

