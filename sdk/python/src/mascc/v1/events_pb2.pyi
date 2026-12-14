from google.protobuf import struct_pb2 as _struct_pb2
from mascc.v1 import txn_pb2 as _txn_pb2
from google.protobuf.internal import containers as _containers
from google.protobuf import descriptor as _descriptor
from google.protobuf import message as _message
from collections.abc import Iterable as _Iterable, Mapping as _Mapping
from typing import ClassVar as _ClassVar, Optional as _Optional, Union as _Union

DESCRIPTOR: _descriptor.FileDescriptor

class EventsRequest(_message.Message):
    __slots__ = ("since", "kinds", "txn", "task", "owner", "workspace", "attention", "coalesce_ms", "buffer", "as_user", "also")
    SINCE_FIELD_NUMBER: _ClassVar[int]
    KINDS_FIELD_NUMBER: _ClassVar[int]
    TXN_FIELD_NUMBER: _ClassVar[int]
    TASK_FIELD_NUMBER: _ClassVar[int]
    OWNER_FIELD_NUMBER: _ClassVar[int]
    WORKSPACE_FIELD_NUMBER: _ClassVar[int]
    ATTENTION_FIELD_NUMBER: _ClassVar[int]
    COALESCE_MS_FIELD_NUMBER: _ClassVar[int]
    BUFFER_FIELD_NUMBER: _ClassVar[int]
    AS_USER_FIELD_NUMBER: _ClassVar[int]
    ALSO_FIELD_NUMBER: _ClassVar[int]
    since: int
    kinds: _containers.RepeatedScalarFieldContainer[str]
    txn: int
    task: str
    owner: str
    workspace: str
    attention: str
    coalesce_ms: int
    buffer: int
    as_user: str
    also: _containers.RepeatedScalarFieldContainer[str]
    def __init__(self, since: _Optional[int] = ..., kinds: _Optional[_Iterable[str]] = ..., txn: _Optional[int] = ..., task: _Optional[str] = ..., owner: _Optional[str] = ..., workspace: _Optional[str] = ..., attention: _Optional[str] = ..., coalesce_ms: _Optional[int] = ..., buffer: _Optional[int] = ..., as_user: _Optional[str] = ..., also: _Optional[_Iterable[str]] = ...) -> None: ...

class EventsStarted(_message.Message):
    __slots__ = ("since", "from_current", "user", "kinds")
    SINCE_FIELD_NUMBER: _ClassVar[int]
    FROM_CURRENT_FIELD_NUMBER: _ClassVar[int]
    USER_FIELD_NUMBER: _ClassVar[int]
    KINDS_FIELD_NUMBER: _ClassVar[int]
    since: int
    from_current: bool
    user: str
    kinds: _containers.RepeatedScalarFieldContainer[str]
    def __init__(self, since: _Optional[int] = ..., from_current: bool = ..., user: _Optional[str] = ..., kinds: _Optional[_Iterable[str]] = ...) -> None: ...

class EventsGap(_message.Message):
    __slots__ = ("resume_from", "reason")
    RESUME_FROM_FIELD_NUMBER: _ClassVar[int]
    REASON_FIELD_NUMBER: _ClassVar[int]
    resume_from: int
    reason: str
    def __init__(self, resume_from: _Optional[int] = ..., reason: _Optional[str] = ...) -> None: ...

class EventWork(_message.Message):
    __slots__ = ("txn", "session", "agent", "owner", "workspace", "workspace_name", "branch", "task")
    TXN_FIELD_NUMBER: _ClassVar[int]
    SESSION_FIELD_NUMBER: _ClassVar[int]
    AGENT_FIELD_NUMBER: _ClassVar[int]
    OWNER_FIELD_NUMBER: _ClassVar[int]
    WORKSPACE_FIELD_NUMBER: _ClassVar[int]
    WORKSPACE_NAME_FIELD_NUMBER: _ClassVar[int]
    BRANCH_FIELD_NUMBER: _ClassVar[int]
    TASK_FIELD_NUMBER: _ClassVar[int]
    txn: int
    session: str
    agent: str
    owner: str
    workspace: str
    workspace_name: str
    branch: str
    task: str
    def __init__(self, txn: _Optional[int] = ..., session: _Optional[str] = ..., agent: _Optional[str] = ..., owner: _Optional[str] = ..., workspace: _Optional[str] = ..., workspace_name: _Optional[str] = ..., branch: _Optional[str] = ..., task: _Optional[str] = ...) -> None: ...

class TouchedFile(_message.Message):
    __slots__ = ("path", "lines", "whole", "symbols")
    PATH_FIELD_NUMBER: _ClassVar[int]
    LINES_FIELD_NUMBER: _ClassVar[int]
    WHOLE_FIELD_NUMBER: _ClassVar[int]
    SYMBOLS_FIELD_NUMBER: _ClassVar[int]
    path: str
    lines: _containers.RepeatedCompositeFieldContainer[_txn_pb2.LineRange]
    whole: bool
    symbols: _containers.RepeatedScalarFieldContainer[str]
    def __init__(self, path: _Optional[str] = ..., lines: _Optional[_Iterable[_Union[_txn_pb2.LineRange, _Mapping]]] = ..., whole: bool = ..., symbols: _Optional[_Iterable[str]] = ...) -> None: ...

class Attention(_message.Message):
    __slots__ = ("files", "calls", "from_revision")
    FILES_FIELD_NUMBER: _ClassVar[int]
    CALLS_FIELD_NUMBER: _ClassVar[int]
    FROM_REVISION_FIELD_NUMBER: _ClassVar[int]
    files: _containers.RepeatedCompositeFieldContainer[TouchedFile]
    calls: int
    from_revision: int
    def __init__(self, files: _Optional[_Iterable[_Union[TouchedFile, _Mapping]]] = ..., calls: _Optional[int] = ..., from_revision: _Optional[int] = ...) -> None: ...

class Warned(_message.Message):
    __slots__ = ("id", "kind", "severity", "path", "sentence", "session", "source_txn", "finding", "envelope")
    ID_FIELD_NUMBER: _ClassVar[int]
    KIND_FIELD_NUMBER: _ClassVar[int]
    SEVERITY_FIELD_NUMBER: _ClassVar[int]
    PATH_FIELD_NUMBER: _ClassVar[int]
    SENTENCE_FIELD_NUMBER: _ClassVar[int]
    SESSION_FIELD_NUMBER: _ClassVar[int]
    SOURCE_TXN_FIELD_NUMBER: _ClassVar[int]
    FINDING_FIELD_NUMBER: _ClassVar[int]
    ENVELOPE_FIELD_NUMBER: _ClassVar[int]
    id: int
    kind: str
    severity: str
    path: str
    sentence: str
    session: str
    source_txn: int
    finding: _struct_pb2.Value
    envelope: _struct_pb2.Value
    def __init__(self, id: _Optional[int] = ..., kind: _Optional[str] = ..., severity: _Optional[str] = ..., path: _Optional[str] = ..., sentence: _Optional[str] = ..., session: _Optional[str] = ..., source_txn: _Optional[int] = ..., finding: _Optional[_Union[_struct_pb2.Value, _Mapping]] = ..., envelope: _Optional[_Union[_struct_pb2.Value, _Mapping]] = ...) -> None: ...

class CheckResult(_message.Message):
    __slots__ = ("command", "source", "ok", "ms")
    COMMAND_FIELD_NUMBER: _ClassVar[int]
    SOURCE_FIELD_NUMBER: _ClassVar[int]
    OK_FIELD_NUMBER: _ClassVar[int]
    MS_FIELD_NUMBER: _ClassVar[int]
    command: str
    source: str
    ok: bool
    ms: int
    def __init__(self, command: _Optional[str] = ..., source: _Optional[str] = ..., ok: bool = ..., ms: _Optional[int] = ...) -> None: ...

class FindingBrief(_message.Message):
    __slots__ = ("kind", "severity", "path", "message")
    KIND_FIELD_NUMBER: _ClassVar[int]
    SEVERITY_FIELD_NUMBER: _ClassVar[int]
    PATH_FIELD_NUMBER: _ClassVar[int]
    MESSAGE_FIELD_NUMBER: _ClassVar[int]
    kind: str
    severity: str
    path: str
    message: str
    def __init__(self, kind: _Optional[str] = ..., severity: _Optional[str] = ..., path: _Optional[str] = ..., message: _Optional[str] = ...) -> None: ...

class Outcome(_message.Message):
    __slots__ = ("result", "target", "candidate", "files", "checks", "summary", "findings", "reason", "target_tip")
    RESULT_FIELD_NUMBER: _ClassVar[int]
    TARGET_FIELD_NUMBER: _ClassVar[int]
    CANDIDATE_FIELD_NUMBER: _ClassVar[int]
    FILES_FIELD_NUMBER: _ClassVar[int]
    CHECKS_FIELD_NUMBER: _ClassVar[int]
    SUMMARY_FIELD_NUMBER: _ClassVar[int]
    FINDINGS_FIELD_NUMBER: _ClassVar[int]
    REASON_FIELD_NUMBER: _ClassVar[int]
    TARGET_TIP_FIELD_NUMBER: _ClassVar[int]
    result: str
    target: str
    candidate: str
    files: _containers.RepeatedScalarFieldContainer[str]
    checks: _containers.RepeatedCompositeFieldContainer[CheckResult]
    summary: str
    findings: _containers.RepeatedCompositeFieldContainer[FindingBrief]
    reason: str
    target_tip: str
    def __init__(self, result: _Optional[str] = ..., target: _Optional[str] = ..., candidate: _Optional[str] = ..., files: _Optional[_Iterable[str]] = ..., checks: _Optional[_Iterable[_Union[CheckResult, _Mapping]]] = ..., summary: _Optional[str] = ..., findings: _Optional[_Iterable[_Union[FindingBrief, _Mapping]]] = ..., reason: _Optional[str] = ..., target_tip: _Optional[str] = ...) -> None: ...

class Event(_message.Message):
    __slots__ = ("revision", "kind", "ts", "work", "fields", "attention", "warned", "outcome")
    REVISION_FIELD_NUMBER: _ClassVar[int]
    KIND_FIELD_NUMBER: _ClassVar[int]
    TS_FIELD_NUMBER: _ClassVar[int]
    WORK_FIELD_NUMBER: _ClassVar[int]
    FIELDS_FIELD_NUMBER: _ClassVar[int]
    ATTENTION_FIELD_NUMBER: _ClassVar[int]
    WARNED_FIELD_NUMBER: _ClassVar[int]
    OUTCOME_FIELD_NUMBER: _ClassVar[int]
    revision: int
    kind: str
    ts: int
    work: EventWork
    fields: _struct_pb2.Struct
    attention: Attention
    warned: Warned
    outcome: Outcome
    def __init__(self, revision: _Optional[int] = ..., kind: _Optional[str] = ..., ts: _Optional[int] = ..., work: _Optional[_Union[EventWork, _Mapping]] = ..., fields: _Optional[_Union[_struct_pb2.Struct, _Mapping]] = ..., attention: _Optional[_Union[Attention, _Mapping]] = ..., warned: _Optional[_Union[Warned, _Mapping]] = ..., outcome: _Optional[_Union[Outcome, _Mapping]] = ...) -> None: ...

class EventsResponse(_message.Message):
    __slots__ = ("revision", "started", "event", "gap")
    REVISION_FIELD_NUMBER: _ClassVar[int]
    STARTED_FIELD_NUMBER: _ClassVar[int]
    EVENT_FIELD_NUMBER: _ClassVar[int]
    GAP_FIELD_NUMBER: _ClassVar[int]
    revision: int
    started: EventsStarted
    event: Event
    gap: EventsGap
    def __init__(self, revision: _Optional[int] = ..., started: _Optional[_Union[EventsStarted, _Mapping]] = ..., event: _Optional[_Union[Event, _Mapping]] = ..., gap: _Optional[_Union[EventsGap, _Mapping]] = ...) -> None: ...
