"""Errors. A harness acts on ``MasccError.code``: the codes of spec/sdk.md, the protocol codes of spec/grpc.md, and
``connection`` (this client could not reach a server, or lost it during a call that is not retried). Codes are the
contract's strings, unchanged; ``ErrorCode`` has them as a ``str`` enum (equal to the strings)."""

from __future__ import annotations

import enum
from typing import Any, Dict, Mapping, Optional

__all__ = [
    "ErrorCode",
    "MasccError",
    "PolicyError",
    "ConflictError",
    "CompactedError",
    "MasccConnectionError",
    "error_from_wire",
]


class ErrorCode(str, enum.Enum):
    # spec/sdk.md, "MasccError codes"
    NOT_A_REPOSITORY = "not-a-repository"
    NOT_ENABLED = "not-enabled"
    NOT_A_WORKSPACE = "not-a-workspace"
    NO_TARGET = "no-target"
    NO_TRANSACTION = "no-transaction"
    CLOSED = "closed"
    UNCOMMITTED_OFF = "uncommitted-off"
    UNSUPPORTED = "unsupported"
    WORKSPACE_BROKEN = "workspace-broken"
    # spec/grpc.md "Errors"
    INVALID = "invalid"
    POLICY = "policy"
    LEASE_EXPIRED = "lease-expired"
    CONFLICT = "conflict"
    COMPACTED = "compacted"
    INTERNAL = "internal"
    # over TCP (a coordinator on another machine)
    UNAUTHENTICATED = "unauthenticated"
    FORBIDDEN = "forbidden"
    # this client
    CONNECTION = "connection"

    def __str__(self) -> str:
        return self.value


class MasccError(Exception):
    """An error with a ``code`` (a string; an ``ErrorCode`` member when this client knows it), a ``message`` for
    people, and ``details``: the other fields of the server's ``MasccError`` (camelCase, as they came)."""

    def __init__(self, code: str, message: str, details: Optional[Mapping[str, Any]] = None) -> None:
        super().__init__(message)
        try:
            self.code: str = ErrorCode(code)
        except ValueError:
            self.code = code  # a code from a newer server: kept as it is
        self.message = message
        self.details: Dict[str, Any] = dict(details or {})

    def __repr__(self) -> str:
        return f"{type(self).__name__}({str(self.code)!r}, {self.message!r})"

    def __str__(self) -> str:
        return self.message


class PolicyError(MasccError):
    """An invalid policy (file or object); the message names the file and key, as the CLI does. Code ``policy``."""

    def __init__(self, message: str, details: Optional[Mapping[str, Any]] = None) -> None:
        super().__init__(ErrorCode.POLICY, message, details)


class ConflictError(MasccError):
    """``commit(expect=...)``: the target or the store moved. The current values: ``target``, ``target_tip``,
    ``revision``. Nothing changed; validate again."""

    def __init__(self, message: str, details: Optional[Mapping[str, Any]] = None) -> None:
        super().__init__(ErrorCode.CONFLICT, message, details)
        self.target: Optional[str] = self.details.get("target")
        self.target_tip: Optional[str] = self.details.get("targetTip")
        self.revision: Optional[int] = self.details.get("revision")


class CompactedError(MasccError):
    """A watch from a revision the server no longer keeps; ``compact_revision`` is the lowest it can serve."""

    def __init__(self, message: str, details: Optional[Mapping[str, Any]] = None) -> None:
        super().__init__(ErrorCode.COMPACTED, message, details)
        self.compact_revision: Optional[int] = self.details.get("compactRevision")


class MasccConnectionError(MasccError):
    """No server answers (and none could be started), or the connection was lost during a call that writes (it is
    not retried: the server may have done it). Code ``connection``."""

    def __init__(self, message: str) -> None:
        super().__init__(ErrorCode.CONNECTION, message)


def error_from_wire(e: Any) -> MasccError:
    """The exception for a server's ``MasccError``."""
    if not isinstance(e, Mapping):
        return MasccError(ErrorCode.INTERNAL, f"mascc serve failed: {e!r}")
    code = str(e.get("code") or "internal")
    message = str(e.get("message") or "mascc serve failed")
    details = {k: v for k, v in e.items() if k not in ("code", "message")}
    if code == "policy":
        return PolicyError(message, details)
    if code == "conflict":
        return ConflictError(message, details)
    if code == "compacted":
        return CompactedError(message, details)
    return MasccError(code, message, details)
