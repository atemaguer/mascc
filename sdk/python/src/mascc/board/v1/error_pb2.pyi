from google.protobuf.internal import containers as _containers
from google.protobuf import descriptor as _descriptor
from google.protobuf import message as _message
from collections.abc import Iterable as _Iterable, Mapping as _Mapping
from typing import ClassVar as _ClassVar, Optional as _Optional

DESCRIPTOR: _descriptor.FileDescriptor

class BoardError(_message.Message):
    __slots__ = ("code", "reason", "message", "next", "revision", "current_revision", "newer", "labels", "holder", "state", "path", "oldest_cursor", "verb", "channel", "decided_by", "retry_after_ms")
    class LabelsEntry(_message.Message):
        __slots__ = ("key", "value")
        KEY_FIELD_NUMBER: _ClassVar[int]
        VALUE_FIELD_NUMBER: _ClassVar[int]
        key: str
        value: str
        def __init__(self, key: _Optional[str] = ..., value: _Optional[str] = ...) -> None: ...
    CODE_FIELD_NUMBER: _ClassVar[int]
    REASON_FIELD_NUMBER: _ClassVar[int]
    MESSAGE_FIELD_NUMBER: _ClassVar[int]
    NEXT_FIELD_NUMBER: _ClassVar[int]
    REVISION_FIELD_NUMBER: _ClassVar[int]
    CURRENT_REVISION_FIELD_NUMBER: _ClassVar[int]
    NEWER_FIELD_NUMBER: _ClassVar[int]
    LABELS_FIELD_NUMBER: _ClassVar[int]
    HOLDER_FIELD_NUMBER: _ClassVar[int]
    STATE_FIELD_NUMBER: _ClassVar[int]
    PATH_FIELD_NUMBER: _ClassVar[int]
    OLDEST_CURSOR_FIELD_NUMBER: _ClassVar[int]
    VERB_FIELD_NUMBER: _ClassVar[int]
    CHANNEL_FIELD_NUMBER: _ClassVar[int]
    DECIDED_BY_FIELD_NUMBER: _ClassVar[int]
    RETRY_AFTER_MS_FIELD_NUMBER: _ClassVar[int]
    code: str
    reason: str
    message: str
    next: str
    revision: int
    current_revision: int
    newer: _containers.RepeatedScalarFieldContainer[str]
    labels: _containers.ScalarMap[str, str]
    holder: str
    state: str
    path: _containers.RepeatedScalarFieldContainer[str]
    oldest_cursor: str
    verb: str
    channel: str
    decided_by: str
    retry_after_ms: int
    def __init__(self, code: _Optional[str] = ..., reason: _Optional[str] = ..., message: _Optional[str] = ..., next: _Optional[str] = ..., revision: _Optional[int] = ..., current_revision: _Optional[int] = ..., newer: _Optional[_Iterable[str]] = ..., labels: _Optional[_Mapping[str, str]] = ..., holder: _Optional[str] = ..., state: _Optional[str] = ..., path: _Optional[_Iterable[str]] = ..., oldest_cursor: _Optional[str] = ..., verb: _Optional[str] = ..., channel: _Optional[str] = ..., decided_by: _Optional[str] = ..., retry_after_ms: _Optional[int] = ...) -> None: ...
