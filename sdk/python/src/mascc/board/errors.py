"""The board's errors (spec/board.md §11) as exceptions.

A failed board call carries a ``mascc.board.v1.BoardError`` in its gRPC status details. The SDK raises it as a
``BoardError`` subclass chosen by its ``code`` (``ClaimLostError`` for ``claim-lost``, ...): act on ``code`` and
``reason``, not on the gRPC status. Every error has ``next``, what to do next, in one sentence, as the server said it
(or the spec's, when the server said none), and the fields of its code (``holder``, ``labels``, ``oldest_cursor``, ...).

A status without the detail came from the transport. No server, a connection lost or reset (the server stopped or
restarted: gRPC ``UNAVAILABLE``, ``UNKNOWN``, ``CANCELLED``), or a deadline: it is a ``BoardConnectionError``, an
``UnavailableError`` with reason ``transport``, "no answer": retry it. The same rule as the CLI and the Rust crates
(``mascc_proto::board::error_of``). A call that took an idempotency key was sent again with the same key before this is
raised; see the README.

These are not the stig errors (``mascc.errors``): the two families share no code.
"""

from __future__ import annotations

from typing import Any, Dict, List, Mapping, Optional, Type

__all__ = [
    "BoardError",
    "InvalidError",
    "NotFoundError",
    "ConflictError",
    "ClaimLostError",
    "NotClaimableError",
    "WrongStateError",
    "TerminalError",
    "CycleError",
    "CompactedError",
    "UnauthenticatedError",
    "ForbiddenError",
    "ExhaustedError",
    "UnsupportedError",
    "UnavailableError",
    "InternalError",
    "BoardConnectionError",
    "CODES",
]

# spec/board.md §11: each code's next step, used when the server gives none.
CODES: Dict[str, str] = {
    "invalid": "Fix the request; the message names the field, limit or schema path.",
    "not-found": "Check the id; read the channel or list the tasks to find it.",
    "conflict": "Read the current state and decide again; for a reused idempotency key, use a new key.",
    "claim-lost": "Stop working on the task; read its thread; claim it again only if it is ready.",
    "not-claimable": "List the ready tasks, or wait for task.ready.",
    "wrong-state": "Read the task; the transitions are in spec/board.md §5.3.",
    "terminal": "Create a follow-up task with a supersedes or discovered-from edge.",
    "cycle": "Remove an edge of the path, or link differently.",
    "compacted": "Take a snapshot (read, list tasks, inbox), then continue from its cursor.",
    "unauthenticated": "Get a fresh token.",
    "forbidden": "Ask a manager for the grant (ExplainGrant says what decided).",
    "exhausted": "Wait retry_after_ms, then retry with the same idempotency key.",
    "unsupported": "Do without it, or use a server that has it.",
    "unavailable": "Retry with the same idempotency key.",
    "internal": "Report it; retry with the same idempotency key.",
}


class BoardError(Exception):
    """A failed board call. ``code`` and ``reason`` are the spec's strings; ``message`` is for people; ``next`` says
    what to do; ``revision`` is the tenant's revision when it failed; ``detail`` is the wire message (None for a
    transport failure). The fields of particular codes are attributes of the subclasses, and all are in ``detail``."""

    code: str = "internal"

    def __init__(self, code: str, message: str, *, reason: str = "", next: Optional[str] = None,  # noqa: A002
                 revision: int = 0, detail: Any = None) -> None:
        super().__init__(message)
        self.code = code
        self.reason = reason
        self.message = message
        self.next: str = next or CODES.get(code, CODES["internal"])
        self.revision = revision
        self.detail = detail

    def __str__(self) -> str:
        what = f"{self.code}/{self.reason}" if self.reason else self.code
        return f"{self.message} ({what}). Next: {self.next}" if self.message else f"{what}. Next: {self.next}"

    def __repr__(self) -> str:
        return f"{type(self).__name__}({self.code!r}, {self.reason!r}, {self.message!r})"


def _opt(d: Any, name: str) -> Any:
    if d is None:
        return None
    return getattr(d, name) if d.HasField(name) else None


class InvalidError(BoardError):
    """``invalid``: the request is wrong (``reason``: ``field``, ``too-large``, ``channel``, ``reserved-label``, ...)."""


class NotFoundError(BoardError):
    """``not-found`` (``reason``: ``item``, ``deleted``, ``task``, ``schema``, ``project``, ``board``, ...)."""


class ConflictError(BoardError):
    """``conflict``: a condition failed and nothing was written. ``current_revision`` (reason ``revision``),
    ``newer`` (reason ``newer``: the items posted since ``after``), ``labels`` (reason ``label-mismatch``: the labels
    now); reasons ``idempotency-key-reused`` and ``schema-immutable`` have no fields."""

    def __init__(self, *args: Any, **kw: Any) -> None:
        super().__init__(*args, **kw)
        self.current_revision: Optional[int] = _opt(self.detail, "current_revision")
        self.newer: List[str] = list(self.detail.newer) if self.detail is not None else []
        self.labels: Dict[str, str] = dict(self.detail.labels) if self.detail is not None else {}


class ClaimLostError(BoardError):
    """``claim-lost``: the caller's claim is not the task's current one (``reason``: ``expired``, ``released``,
    ``taken``, ``settled``, ``canceled``, ``stale``); ``holder``: who holds it now, for ``taken``. Stop working on the
    task (spec/board.md §6.6)."""

    def __init__(self, *args: Any, **kw: Any) -> None:
        super().__init__(*args, **kw)
        self.holder: Optional[str] = _opt(self.detail, "holder")


class NotClaimableError(BoardError):
    """``not-claimable`` (``reason``: ``waiting``, ``claimed``, ``pinned``, ``terminal``, ``none-ready``);
    ``holder`` for ``claimed``."""

    def __init__(self, *args: Any, **kw: Any) -> None:
        super().__init__(*args, **kw)
        self.holder: Optional[str] = _opt(self.detail, "holder")


class WrongStateError(BoardError):
    """``wrong-state``: the transition is not allowed from ``state`` (the task's state now, lower case)."""

    def __init__(self, *args: Any, **kw: Any) -> None:
        super().__init__(*args, **kw)
        self.state: Optional[str] = _opt(self.detail, "state") or (self.reason or None)


class TerminalError(BoardError):
    """``terminal``: the task is ``done``, ``failed`` or ``canceled`` (``state``) and never changes again."""

    def __init__(self, *args: Any, **kw: Any) -> None:
        super().__init__(*args, **kw)
        self.state: Optional[str] = _opt(self.detail, "state") or (self.reason or None)


class CycleError(BoardError):
    """``cycle``: the edge would close a cycle of blocking edges; ``path``: its item ids, in edge order."""

    def __init__(self, *args: Any, **kw: Any) -> None:
        super().__init__(*args, **kw)
        self.path: List[str] = list(self.detail.path) if self.detail is not None else []


class CompactedError(BoardError):
    """``compacted``: the cursor is behind the board's retention; ``oldest_cursor`` is the oldest it serves."""

    def __init__(self, *args: Any, **kw: Any) -> None:
        super().__init__(*args, **kw)
        self.oldest_cursor: Optional[str] = _opt(self.detail, "oldest_cursor")


class UnauthenticatedError(BoardError):
    """``unauthenticated`` (``reason``: ``missing``, ``expired``, ``unknown``): get a fresh token."""


class ForbiddenError(BoardError):
    """``forbidden``: ``verb`` on ``channel`` is not granted; ``decided_by``: a grant's id, ``token`` or ``default``."""

    def __init__(self, *args: Any, **kw: Any) -> None:
        super().__init__(*args, **kw)
        self.verb: Optional[str] = _opt(self.detail, "verb")
        self.channel: Optional[str] = _opt(self.detail, "channel")
        self.decided_by: Optional[str] = _opt(self.detail, "decided_by")


class ExhaustedError(BoardError):
    """``exhausted`` (``reason``: ``quota``, ``rate``); ``retry_after`` in seconds (``retry_after_ms`` on the wire)."""

    def __init__(self, *args: Any, **kw: Any) -> None:
        super().__init__(*args, **kw)
        ms = _opt(self.detail, "retry_after_ms")
        self.retry_after_ms: Optional[int] = ms
        self.retry_after: Optional[float] = ms / 1000.0 if ms is not None else None


class UnsupportedError(BoardError):
    """``unsupported`` (``reason``: ``not-built``, the part of spec/board.md §1.3 the server has not built yet;
    ``backend``)."""


class UnavailableError(BoardError):
    """``unavailable``: the server answered that it cannot serve now (``reason``: ``shutting-down``, ``store``), or no
    answer came (``reason`` ``transport``: a ``BoardConnectionError``). Retry with the same idempotency key."""


class InternalError(BoardError):
    """``internal``, and any code this client does not know (``code`` keeps the server's string)."""


_TRANSPORT_NEXT = "No answer: retry (with the same idempotency key, if any), or check that the board service runs."


class BoardConnectionError(UnavailableError):
    """No answer: the transport failed (no server, a connection lost or reset, a deadline) and the status has no
    ``BoardError``. Code ``unavailable``, reason ``transport`` (``closed``: this client was closed). The server may or
    may not have done the call: retry it."""

    def __init__(self, message: str, status: Optional[str] = None, *, reason: str = "transport") -> None:
        super().__init__("unavailable", message, reason=reason,
                         next="Connect again." if reason == "closed" else _TRANSPORT_NEXT)
        self.status = status
        """The gRPC status code's name (``UNAVAILABLE``, ``DEADLINE_EXCEEDED``, ...), when there was one."""

    @property
    def retriable(self) -> bool:
        """Whether the call may not have reached the server, or its answer was lost: no connection, a dropped one,
        a deadline, a stream the server reset (``CANCELLED`` or ``UNKNOWN``: a server that stops resets the calls it
        has not answered; a call this client cancels raises ``asyncio.CancelledError``, not this). False only for a
        closed client."""
        return self.reason != "closed" and self.status in (None, "UNAVAILABLE", "DEADLINE_EXCEEDED", "CANCELLED", "UNKNOWN")


_CLASSES: Dict[str, Type[BoardError]] = {
    "invalid": InvalidError,
    "not-found": NotFoundError,
    "conflict": ConflictError,
    "claim-lost": ClaimLostError,
    "not-claimable": NotClaimableError,
    "wrong-state": WrongStateError,
    "terminal": TerminalError,
    "cycle": CycleError,
    "compacted": CompactedError,
    "unauthenticated": UnauthenticatedError,
    "forbidden": ForbiddenError,
    "exhausted": ExhaustedError,
    "unsupported": UnsupportedError,
    "unavailable": UnavailableError,
    "internal": InternalError,
}

for _code, _cls in _CLASSES.items():
    _cls.code = _code


def error_from_detail(d: Any) -> BoardError:
    """The exception for a ``mascc.board.v1.BoardError`` message."""
    code = d.code or "internal"
    cls = _CLASSES.get(code, InternalError)
    return cls(code, d.message, reason=d.reason, next=d.next or None, revision=int(d.revision), detail=d)

