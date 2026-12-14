from google.protobuf import struct_pb2 as _struct_pb2
from google.protobuf import descriptor as _descriptor
from google.protobuf import message as _message
from collections.abc import Mapping as _Mapping
from typing import ClassVar as _ClassVar, Optional as _Optional, Union as _Union

DESCRIPTOR: _descriptor.FileDescriptor

class InvalidateEvent(_message.Message):
    __slots__ = ("session", "notification", "kind", "severity", "path", "message", "source_txn")
    SESSION_FIELD_NUMBER: _ClassVar[int]
    NOTIFICATION_FIELD_NUMBER: _ClassVar[int]
    KIND_FIELD_NUMBER: _ClassVar[int]
    SEVERITY_FIELD_NUMBER: _ClassVar[int]
    PATH_FIELD_NUMBER: _ClassVar[int]
    MESSAGE_FIELD_NUMBER: _ClassVar[int]
    SOURCE_TXN_FIELD_NUMBER: _ClassVar[int]
    session: str
    notification: int
    kind: str
    severity: str
    path: str
    message: str
    source_txn: int
    def __init__(self, session: _Optional[str] = ..., notification: _Optional[int] = ..., kind: _Optional[str] = ..., severity: _Optional[str] = ..., path: _Optional[str] = ..., message: _Optional[str] = ..., source_txn: _Optional[int] = ...) -> None: ...

class LandEvent(_message.Message):
    __slots__ = ("target", "commit")
    TARGET_FIELD_NUMBER: _ClassVar[int]
    COMMIT_FIELD_NUMBER: _ClassVar[int]
    target: str
    commit: str
    def __init__(self, target: _Optional[str] = ..., commit: _Optional[str] = ...) -> None: ...

class SyncEvent(_message.Message):
    __slots__ = ("skipped",)
    SKIPPED_FIELD_NUMBER: _ClassVar[int]
    skipped: bool
    def __init__(self, skipped: bool = ...) -> None: ...

class LeaseEvent(_message.Message):
    __slots__ = ("lease", "session")
    LEASE_FIELD_NUMBER: _ClassVar[int]
    SESSION_FIELD_NUMBER: _ClassVar[int]
    lease: int
    session: str
    def __init__(self, lease: _Optional[int] = ..., session: _Optional[str] = ...) -> None: ...

class WatchEvent(_message.Message):
    __slots__ = ("revision", "event", "txn", "ts", "detail", "invalidate", "land", "sync", "lease")
    REVISION_FIELD_NUMBER: _ClassVar[int]
    EVENT_FIELD_NUMBER: _ClassVar[int]
    TXN_FIELD_NUMBER: _ClassVar[int]
    TS_FIELD_NUMBER: _ClassVar[int]
    DETAIL_FIELD_NUMBER: _ClassVar[int]
    INVALIDATE_FIELD_NUMBER: _ClassVar[int]
    LAND_FIELD_NUMBER: _ClassVar[int]
    SYNC_FIELD_NUMBER: _ClassVar[int]
    LEASE_FIELD_NUMBER: _ClassVar[int]
    revision: int
    event: str
    txn: int
    ts: int
    detail: _struct_pb2.Value
    invalidate: InvalidateEvent
    land: LandEvent
    sync: SyncEvent
    lease: LeaseEvent
    def __init__(self, revision: _Optional[int] = ..., event: _Optional[str] = ..., txn: _Optional[int] = ..., ts: _Optional[int] = ..., detail: _Optional[_Union[_struct_pb2.Value, _Mapping]] = ..., invalidate: _Optional[_Union[InvalidateEvent, _Mapping]] = ..., land: _Optional[_Union[LandEvent, _Mapping]] = ..., sync: _Optional[_Union[SyncEvent, _Mapping]] = ..., lease: _Optional[_Union[LeaseEvent, _Mapping]] = ...) -> None: ...
