"""mascc.board.v1 without I/O: the address, the connection's metadata, the requests built from Python values, and the
errors read from a failed call's status. Shared by the asyncio client and the blocking one."""

from __future__ import annotations

import enum
import os
import uuid
from dataclasses import dataclass
from typing import Any, Iterable, Mapping, Optional, Sequence, Tuple, Union

from google.protobuf import json_format, struct_pb2
from google.protobuf.message import DecodeError

from .._version import VERSION
from .errors import (BoardConnectionError, BoardError, ForbiddenError, InternalError, InvalidError, UnauthenticatedError,
                     UnsupportedError, error_from_detail)
from .v1 import board_pb2, error_pb2, events_pb2, types_pb2

CLIENT = f"mascc-python/{VERSION}"
OPTIONS_METADATA = "mascc-board-options-bin"
STATUS_DETAILS = "grpc-status-details-bin"
ERROR_TYPE_URL = "type.googleapis.com/mascc.board.v1.BoardError"

ActorLike = Union[str, types_pb2.Actor]
"""An actor: an ``Actor``, or its name: ``"ada"`` (a principal), ``"fx via ada"`` (the profile ``fx`` of ``ada``)."""
RefLike = Union[types_pb2.Ref, Tuple[str, str], Tuple[str, str, str], Mapping[str, Any]]
"""A reference: a ``Ref``, ``(kind, value)``, ``(kind, value, repo)``, or a dict of its fields."""
BlockLike = Union[types_pb2.DataBlock, Tuple[str, int, Any], Mapping[str, Any]]
"""Typed data: a ``DataBlock``, ``(schema, version, data)`` or ``{"schema", "version", "data"}`` (data: any JSON)."""


# ---------------------------------------------------------------- the address


@dataclass(frozen=True)
class Address:
    """Where the board listens (spec/board.md §10.2): a Unix socket (``unix:<path>``, the socket's file mode is the
    authentication), or ``<host>:<port>`` over TCP, always with TLS and, usually, a bearer token."""

    target: str
    """The gRPC target."""
    tls: bool
    token: Optional[str] = None
    ca: Optional[bytes] = None

    def metadata(self) -> Tuple[Tuple[str, str], ...]:
        return (("authorization", f"Bearer {self.token}"),) if self.token else ()

    def __str__(self) -> str:
        return self.target


def parse_address(address: str, token: Optional[str] = None, ca: Optional[bytes] = None) -> Address:
    """``unix:<path>`` (also ``unix://<path>``, or a path that starts with ``/`` or ``.``), else ``<host>:<port>``
    (also ``https://<host>:<port>``; IPv6 in brackets) with TLS: the server's certificate must be signed by ``ca``
    (PEM), else by the usual roots."""
    a = address.strip()
    if not a:
        raise InvalidError("invalid", "no board address", reason="field")
    if a.startswith("unix:"):
        path = a[len("unix:"):]
        if path.startswith("//"):
            path = path[2:]
        if not path:
            raise InvalidError("invalid", f"not a board address: {address} (unix:<path>)", reason="field")
        return Address("unix:" + os.path.abspath(path), tls=False, token=token)
    if a.startswith(("/", ".")):
        return Address("unix:" + os.path.abspath(a), tls=False, token=token)
    for prefix in ("https://", "grpcs://", "tls://", "tcp://"):
        if a.startswith(prefix):
            a = a[len(prefix):]
            break
    a = a.rstrip("/")
    if a.startswith("["):
        host, _, port = a[1:].partition("]:")
        target = f"[{host}]:{port}"
    else:
        host, _, port = a.rpartition(":")
        target = f"{host}:{port}"
    if not host or not port.isdigit():
        raise InvalidError("invalid", f"not a board address: {address} (unix:<path>, or <host>:<port>)", reason="field")
    return Address(target, tls=True, token=token, ca=ca)


def options_message(project: Optional[str], board: Optional[str], profile: Optional[str]) -> board_pb2.BoardOptions:
    o = board_pb2.BoardOptions(client=CLIENT)
    if project is not None:
        o.project = project
    if board is not None:
        o.board = board
    if profile is not None:
        o.profile = profile
    return o


# ---------------------------------------------------------------- errors


def error_of(e: Any) -> BoardError:
    """The exception for a failed call: its ``BoardError`` detail, else one made from the status: a
    ``BoardConnectionError`` (``unavailable`` reason ``transport``) for no answer (``UNKNOWN``, ``UNAVAILABLE``,
    ``CANCELLED``, ``DEADLINE_EXCEEDED``), as ``mascc_proto::board::error_of`` does."""
    try:
        trailers = e.trailing_metadata() or ()
    except Exception:
        trailers = ()
    from google.rpc import status_pb2  # type: ignore[import-untyped]

    for k, v in trailers:
        if k != STATUS_DETAILS or not isinstance(v, bytes):
            continue
        try:
            st = status_pb2.Status.FromString(v)
        except DecodeError:
            break
        for a in st.details:
            if a.type_url == ERROR_TYPE_URL:
                d = error_pb2.BoardError()
                a.Unpack(d)
                return error_from_detail(d)
    try:
        status: Optional[str] = e.code().name
        what = f"{status}: {e.details()}"
    except Exception:
        status, what = None, repr(e)
    if status == "UNIMPLEMENTED":
        # A server without the call at all (an older one, or not a board): what `unsupported` says when it has it.
        return UnsupportedError("unsupported", f"the board service does not have this call ({what})")
    if status in (None, "UNKNOWN", "UNAVAILABLE", "CANCELLED", "DEADLINE_EXCEEDED"):
        # No answer: no server, a connection lost or reset (a server stopping or restarting), a deadline.
        return BoardConnectionError(f"no answer from the board service ({what})", status)
    if status == "UNAUTHENTICATED":
        return UnauthenticatedError("unauthenticated", f"the board service refused the credentials ({what})")
    if status == "PERMISSION_DENIED":
        return ForbiddenError("forbidden", f"the board service refused the call ({what})")
    return InternalError("internal", f"the board service failed ({what})")


def new_key() -> str:
    """A fresh idempotency key (spec/board.md §4.1): random, 32 hexadecimal digits."""
    return uuid.uuid4().hex


# ---------------------------------------------------------------- values


def actor(a: ActorLike) -> types_pb2.Actor:
    if isinstance(a, types_pb2.Actor):
        return a
    if not isinstance(a, str):
        raise TypeError(f"an actor is a name or an Actor, not {type(a).__name__}")
    profile, sep, principal = a.partition(" via ")
    if sep:
        return types_pb2.Actor(principal=principal.strip(), profile=profile.strip())
    return types_pb2.Actor(principal=a.strip())


def actor_name(a: types_pb2.Actor) -> str:
    """``"ada"``, or ``"fx via ada"`` for a profile."""
    return f"{a.profile} via {a.principal}" if a.profile else a.principal


def _enum(value: Any, enum_type: Any, prefix: str, what: str) -> Any:
    """A proto enum from its number, its name (``TASK_STATE_IN_REVIEW``) or its word (``ask``, ``in_review``, ``in-review``)."""
    if isinstance(value, enum.Enum):
        value = value.value
    if isinstance(value, int):
        return value
    if isinstance(value, str):
        name = value.strip().upper().replace("-", "_")
        if not name.startswith(prefix):
            name = prefix + name
        try:
            return int(enum_type.Value(name))
        except ValueError:
            pass
    raise InvalidError("invalid", f"not a {what}: {value!r}", reason="field")


def word(value: int, enum_type: Any, prefix: str) -> str:
    """The word of an enum value: ``TASK_STATE_IN_REVIEW`` -> ``in_review`` (as the ``mascc.task`` label has it)."""
    return str(enum_type.Name(value))[len(prefix):].lower()


# The requests a board has by default (spec/board.md §7.1): each request's kind, and the kinds of the replies that
# answer it. Every other kind is a name with no meaning to the board.
DEFAULT_REQUESTS: Mapping[str, tuple[str, ...]] = {"ask": ("answer",), "proposal": ("accept", "reject")}


def kind_of(item: Any) -> str:
    """An item's message kind (spec/board.md §7.1, an open string); empty for a task."""
    return str(item.message_kind_name)


def task_state(s: Any) -> Any:
    return _enum(s, types_pb2.TaskState, "TASK_STATE_", "task state")


def phase(p: Any) -> Any:
    return _enum(p, types_pb2.Phase, "PHASE_", "phase")


def presence(p: Any) -> Any:
    return _enum(p, types_pb2.Presence, "PRESENCE_", "presence")


def struct(d: Optional[Mapping[str, Any]]) -> Optional[struct_pb2.Struct]:
    if d is None:
        return None
    if isinstance(d, struct_pb2.Struct):
        return d
    s = struct_pb2.Struct()
    json_format.ParseDict(dict(d), s)
    return s


def value(v: Any) -> struct_pb2.Value:
    if isinstance(v, struct_pb2.Value):
        return v
    out = struct_pb2.Value()
    json_format.ParseDict(v, out)
    return out


def block(b: BlockLike) -> types_pb2.DataBlock:
    if isinstance(b, types_pb2.DataBlock):
        return b
    if isinstance(b, Mapping):
        return types_pb2.DataBlock(schema=b["schema"], version=int(b["version"]), data=value(b.get("data")))
    schema, version, data = b
    return types_pb2.DataBlock(schema=schema, version=int(version), data=value(data))


def ref(r: RefLike) -> types_pb2.Ref:
    if isinstance(r, types_pb2.Ref):
        return r
    if isinstance(r, Mapping):
        out = types_pb2.Ref(kind=r["kind"], value=r["value"])
        if r.get("repo") is not None:
            out.repo = r["repo"]
        return out
    kind, val, *repo = r
    out = types_pb2.Ref(kind=kind, value=val)
    if repo:
        out.repo = repo[0]
    return out


def item_draft(text: str = "", *, kind: Optional[str] = None, title: str = "", to: Iterable[ActorLike] = (),
               labels: Optional[Mapping[str, str]] = None, data: Iterable[BlockLike] = (),
               refs: Iterable[RefLike] = ()) -> board_pb2.ItemDraft:
    d = board_pb2.ItemDraft(title=title, text=text, labels=dict(labels or {}))
    if kind is not None:
        d.message_kind_name = str(kind)
    d.to.extend(actor(a) for a in to)
    d.data.extend(block(b) for b in data)
    d.refs.extend(ref(r) for r in refs)
    return d


def acceptance(a: Any) -> Optional[types_pb2.Acceptance]:
    """``"text"``, ``(text, command)``, ``{"text", "command"}`` or an ``Acceptance``."""
    if a is None or isinstance(a, types_pb2.Acceptance):
        return a
    if isinstance(a, str):
        return types_pb2.Acceptance(text=a)
    if isinstance(a, Mapping):
        out = types_pb2.Acceptance(text=a.get("text", ""))
        if a.get("command") is not None:
            out.command = a["command"]
        return out
    text, command = a
    out = types_pb2.Acceptance(text=text)
    if command is not None:
        out.command = command
    return out


def task_draft(title: str, text: str = "", *, labels: Optional[Mapping[str, str]] = None,
               data: Iterable[BlockLike] = (), refs: Iterable[RefLike] = (), owner: Optional[ActorLike] = None,
               pinned: Optional[ActorLike] = None, acceptance: Any = None, scope: Iterable[str] = (),
               max_attempts: Optional[int] = None, needs: Iterable[str] = (),
               parent: Optional[str] = None) -> board_pb2.TaskDraft:
    d = board_pb2.TaskDraft(title=title, text=text, labels=dict(labels or {}), scope=list(scope), needs=list(needs))
    d.data.extend(block(b) for b in data)
    d.refs.extend(ref(r) for r in refs)
    if owner is not None:
        d.owner.CopyFrom(actor(owner))
    if pinned is not None:
        d.pinned.CopyFrom(actor(pinned))
    acc = _acceptance(acceptance)
    if acc is not None:
        d.acceptance.CopyFrom(acc)
    if max_attempts is not None:
        d.max_attempts = max_attempts
    if parent is not None:
        d.parent = parent
    return d


_acceptance = acceptance


def task_result(result: Any = None, *, data: Iterable[BlockLike] = (), refs: Iterable[RefLike] = ()) -> types_pb2.TaskResult:
    """A ``TaskResult`` from a ``TaskResult``, a text, or a dict ``{"text", "data", "refs"}``."""
    if isinstance(result, types_pb2.TaskResult):
        out = types_pb2.TaskResult()
        out.CopyFrom(result)
    elif isinstance(result, Mapping):
        out = types_pb2.TaskResult(text=str(result.get("text", "")))
        out.data.extend(block(b) for b in result.get("data", ()))
        out.refs.extend(ref(r) for r in result.get("refs", ()))
    else:
        out = types_pb2.TaskResult(text="" if result is None else str(result))
    out.data.extend(block(b) for b in data)
    out.refs.extend(ref(r) for r in refs)
    return out


def event_filter(filter: Optional[events_pb2.EventFilter] = None, *, channels: Sequence[str] = (),  # noqa: A002
                 threads: Sequence[str] = (), types: Sequence[str] = (), to_me: bool = False,
                 labels: Sequence[str] = (), task_states: Sequence[Any] = (),
                 actors: Sequence[ActorLike] = (), authors: Sequence[ActorLike] = (),
                 kinds: Sequence[str] = ()) -> events_pb2.EventFilter:
    """An ``EventFilter`` (spec/board.md §8.5): ``filter`` as given, with the keyword lists added to it. Event types
    may be short: ``"item.posted"`` is ``"mascc.board.item.posted.v1"``. ``authors``: item events whose item one of
    these actors wrote; ``kinds``: item events whose item has one of these kinds, an item kind (``"message"``,
    ``"task"``) or a message kind (``"ask"``, ``"evidence"``, any name)."""
    f = events_pb2.EventFilter()
    if filter is not None:
        f.CopyFrom(filter)
    f.channels.extend(channels)
    f.threads.extend(threads)
    f.types.extend(event_type(t) for t in types)
    if to_me:
        f.to_me = True
    f.labels.extend(labels)
    f.task_states.extend(task_state(s) for s in task_states)
    f.actors.extend(a if isinstance(a, str) else actor_name(a) for a in actors)
    f.authors.extend(a if isinstance(a, str) else actor_name(a) for a in authors)
    f.kinds.extend(kinds)
    return f


def event_type(t: str) -> str:
    """``"item.posted"`` -> ``"mascc.board.item.posted.v1"``; a full type is kept."""
    if t.startswith("mascc.") or "." not in t:
        return t
    return f"mascc.board.{t}.v1"


def ms(seconds: Optional[float]) -> Optional[int]:
    return None if seconds is None else int(round(seconds * 1000))
