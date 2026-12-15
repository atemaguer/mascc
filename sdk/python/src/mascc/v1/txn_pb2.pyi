from google.protobuf import struct_pb2 as _struct_pb2
from google.protobuf.internal import containers as _containers
from google.protobuf.internal import enum_type_wrapper as _enum_type_wrapper
from google.protobuf import descriptor as _descriptor
from google.protobuf import message as _message
from collections.abc import Iterable as _Iterable, Mapping as _Mapping
from typing import ClassVar as _ClassVar, Optional as _Optional, Union as _Union

DESCRIPTOR: _descriptor.FileDescriptor

class LeaseState(int, metaclass=_enum_type_wrapper.EnumTypeWrapper):
    __slots__ = ()
    LEASE_STATE_UNSPECIFIED: _ClassVar[LeaseState]
    LEASE_STATE_ACTIVE: _ClassVar[LeaseState]
    LEASE_STATE_EXPIRED: _ClassVar[LeaseState]
    LEASE_STATE_NONE: _ClassVar[LeaseState]

class SyncSkipReason(int, metaclass=_enum_type_wrapper.EnumTypeWrapper):
    __slots__ = ()
    SYNC_SKIP_REASON_UNSPECIFIED: _ClassVar[SyncSkipReason]
    SYNC_SKIP_REASON_NOT_CLEAN: _ClassVar[SyncSkipReason]
    SYNC_SKIP_REASON_IN_PROGRESS_OP: _ClassVar[SyncSkipReason]
    SYNC_SKIP_REASON_BUDGET: _ClassVar[SyncSkipReason]
    SYNC_SKIP_REASON_POLICY: _ClassVar[SyncSkipReason]
    SYNC_SKIP_REASON_NO_CHANGE: _ClassVar[SyncSkipReason]
    SYNC_SKIP_REASON_NOT_RELEVANT: _ClassVar[SyncSkipReason]
    SYNC_SKIP_REASON_FAILED: _ClassVar[SyncSkipReason]

class LandOutcome(int, metaclass=_enum_type_wrapper.EnumTypeWrapper):
    __slots__ = ()
    LAND_OUTCOME_UNSPECIFIED: _ClassVar[LandOutcome]
    LAND_OUTCOME_LANDED: _ClassVar[LandOutcome]
    LAND_OUTCOME_REJECTED: _ClassVar[LandOutcome]
    LAND_OUTCOME_WOULD_LAND: _ClassVar[LandOutcome]
    LAND_OUTCOME_DEFERRED: _ClassVar[LandOutcome]
    LAND_OUTCOME_PARTIAL: _ClassVar[LandOutcome]
LEASE_STATE_UNSPECIFIED: LeaseState
LEASE_STATE_ACTIVE: LeaseState
LEASE_STATE_EXPIRED: LeaseState
LEASE_STATE_NONE: LeaseState
SYNC_SKIP_REASON_UNSPECIFIED: SyncSkipReason
SYNC_SKIP_REASON_NOT_CLEAN: SyncSkipReason
SYNC_SKIP_REASON_IN_PROGRESS_OP: SyncSkipReason
SYNC_SKIP_REASON_BUDGET: SyncSkipReason
SYNC_SKIP_REASON_POLICY: SyncSkipReason
SYNC_SKIP_REASON_NO_CHANGE: SyncSkipReason
SYNC_SKIP_REASON_NOT_RELEVANT: SyncSkipReason
SYNC_SKIP_REASON_FAILED: SyncSkipReason
LAND_OUTCOME_UNSPECIFIED: LandOutcome
LAND_OUTCOME_LANDED: LandOutcome
LAND_OUTCOME_REJECTED: LandOutcome
LAND_OUTCOME_WOULD_LAND: LandOutcome
LAND_OUTCOME_DEFERRED: LandOutcome
LAND_OUTCOME_PARTIAL: LandOutcome

class LineRange(_message.Message):
    __slots__ = ("start", "end")
    START_FIELD_NUMBER: _ClassVar[int]
    END_FIELD_NUMBER: _ClassVar[int]
    start: int
    end: int
    def __init__(self, start: _Optional[int] = ..., end: _Optional[int] = ...) -> None: ...

class Workspace(_message.Message):
    __slots__ = ("id", "repository", "kind", "machine", "locator", "target", "user")
    ID_FIELD_NUMBER: _ClassVar[int]
    REPOSITORY_FIELD_NUMBER: _ClassVar[int]
    KIND_FIELD_NUMBER: _ClassVar[int]
    MACHINE_FIELD_NUMBER: _ClassVar[int]
    LOCATOR_FIELD_NUMBER: _ClassVar[int]
    TARGET_FIELD_NUMBER: _ClassVar[int]
    USER_FIELD_NUMBER: _ClassVar[int]
    id: str
    repository: str
    kind: str
    machine: str
    locator: str
    target: str
    user: str
    def __init__(self, id: _Optional[str] = ..., repository: _Optional[str] = ..., kind: _Optional[str] = ..., machine: _Optional[str] = ..., locator: _Optional[str] = ..., target: _Optional[str] = ..., user: _Optional[str] = ...) -> None: ...

class TxnHandle(_message.Message):
    __slots__ = ("id", "workspace_id", "session", "agent", "task")
    ID_FIELD_NUMBER: _ClassVar[int]
    WORKSPACE_ID_FIELD_NUMBER: _ClassVar[int]
    SESSION_FIELD_NUMBER: _ClassVar[int]
    AGENT_FIELD_NUMBER: _ClassVar[int]
    TASK_FIELD_NUMBER: _ClassVar[int]
    id: int
    workspace_id: str
    session: str
    agent: str
    task: str
    def __init__(self, id: _Optional[int] = ..., workspace_id: _Optional[str] = ..., session: _Optional[str] = ..., agent: _Optional[str] = ..., task: _Optional[str] = ...) -> None: ...

class ReadObservation(_message.Message):
    __slots__ = ("path", "lines", "content", "version_before")
    PATH_FIELD_NUMBER: _ClassVar[int]
    LINES_FIELD_NUMBER: _ClassVar[int]
    CONTENT_FIELD_NUMBER: _ClassVar[int]
    VERSION_BEFORE_FIELD_NUMBER: _ClassVar[int]
    path: str
    lines: LineRange
    content: str
    version_before: str
    def __init__(self, path: _Optional[str] = ..., lines: _Optional[_Union[LineRange, _Mapping]] = ..., content: _Optional[str] = ..., version_before: _Optional[str] = ...) -> None: ...

class ToolCall(_message.Message):
    __slots__ = ("name", "input")
    NAME_FIELD_NUMBER: _ClassVar[int]
    INPUT_FIELD_NUMBER: _ClassVar[int]
    name: str
    input: _struct_pb2.Value
    def __init__(self, name: _Optional[str] = ..., input: _Optional[_Union[_struct_pb2.Value, _Mapping]] = ...) -> None: ...

class WriteObservation(_message.Message):
    __slots__ = ("path", "before", "created", "after", "deleted", "lines", "old_lines", "version_before", "version_after", "tool")
    PATH_FIELD_NUMBER: _ClassVar[int]
    BEFORE_FIELD_NUMBER: _ClassVar[int]
    CREATED_FIELD_NUMBER: _ClassVar[int]
    AFTER_FIELD_NUMBER: _ClassVar[int]
    DELETED_FIELD_NUMBER: _ClassVar[int]
    LINES_FIELD_NUMBER: _ClassVar[int]
    OLD_LINES_FIELD_NUMBER: _ClassVar[int]
    VERSION_BEFORE_FIELD_NUMBER: _ClassVar[int]
    VERSION_AFTER_FIELD_NUMBER: _ClassVar[int]
    TOOL_FIELD_NUMBER: _ClassVar[int]
    path: str
    before: str
    created: bool
    after: str
    deleted: bool
    lines: LineRange
    old_lines: LineRange
    version_before: str
    version_after: str
    tool: ToolCall
    def __init__(self, path: _Optional[str] = ..., before: _Optional[str] = ..., created: bool = ..., after: _Optional[str] = ..., deleted: bool = ..., lines: _Optional[_Union[LineRange, _Mapping]] = ..., old_lines: _Optional[_Union[LineRange, _Mapping]] = ..., version_before: _Optional[str] = ..., version_after: _Optional[str] = ..., tool: _Optional[_Union[ToolCall, _Mapping]] = ...) -> None: ...

class SearchObservation(_message.Message):
    __slots__ = ("pattern", "matches", "path", "glob")
    PATTERN_FIELD_NUMBER: _ClassVar[int]
    MATCHES_FIELD_NUMBER: _ClassVar[int]
    PATH_FIELD_NUMBER: _ClassVar[int]
    GLOB_FIELD_NUMBER: _ClassVar[int]
    pattern: str
    matches: _containers.RepeatedScalarFieldContainer[str]
    path: str
    glob: bool
    def __init__(self, pattern: _Optional[str] = ..., matches: _Optional[_Iterable[str]] = ..., path: _Optional[str] = ..., glob: bool = ...) -> None: ...

class Observation(_message.Message):
    __slots__ = ("read", "write", "search")
    READ_FIELD_NUMBER: _ClassVar[int]
    WRITE_FIELD_NUMBER: _ClassVar[int]
    SEARCH_FIELD_NUMBER: _ClassVar[int]
    read: ReadObservation
    write: WriteObservation
    search: SearchObservation
    def __init__(self, read: _Optional[_Union[ReadObservation, _Mapping]] = ..., write: _Optional[_Union[WriteObservation, _Mapping]] = ..., search: _Optional[_Union[SearchObservation, _Mapping]] = ...) -> None: ...

class Source(_message.Message):
    __slots__ = ("agent", "workspace")
    AGENT_FIELD_NUMBER: _ClassVar[int]
    WORKSPACE_FIELD_NUMBER: _ClassVar[int]
    agent: str
    workspace: str
    def __init__(self, agent: _Optional[str] = ..., workspace: _Optional[str] = ...) -> None: ...

class InvalidatedRead(_message.Message):
    __slots__ = ("path", "symbol", "via", "lines", "use_path", "version_read", "version_now")
    PATH_FIELD_NUMBER: _ClassVar[int]
    SYMBOL_FIELD_NUMBER: _ClassVar[int]
    VIA_FIELD_NUMBER: _ClassVar[int]
    LINES_FIELD_NUMBER: _ClassVar[int]
    USE_PATH_FIELD_NUMBER: _ClassVar[int]
    VERSION_READ_FIELD_NUMBER: _ClassVar[int]
    VERSION_NOW_FIELD_NUMBER: _ClassVar[int]
    path: str
    symbol: str
    via: str
    lines: LineRange
    use_path: str
    version_read: str
    version_now: str
    def __init__(self, path: _Optional[str] = ..., symbol: _Optional[str] = ..., via: _Optional[str] = ..., lines: _Optional[_Union[LineRange, _Mapping]] = ..., use_path: _Optional[str] = ..., version_read: _Optional[str] = ..., version_now: _Optional[str] = ...) -> None: ...

class Warning(_message.Message):
    __slots__ = ("kind", "severity", "path", "symbol", "facet", "source", "text", "relevant", "created_at", "read", "as_of", "envelope", "hunks", "more_hunks", "delivery")
    KIND_FIELD_NUMBER: _ClassVar[int]
    SEVERITY_FIELD_NUMBER: _ClassVar[int]
    PATH_FIELD_NUMBER: _ClassVar[int]
    SYMBOL_FIELD_NUMBER: _ClassVar[int]
    FACET_FIELD_NUMBER: _ClassVar[int]
    SOURCE_FIELD_NUMBER: _ClassVar[int]
    TEXT_FIELD_NUMBER: _ClassVar[int]
    RELEVANT_FIELD_NUMBER: _ClassVar[int]
    CREATED_AT_FIELD_NUMBER: _ClassVar[int]
    READ_FIELD_NUMBER: _ClassVar[int]
    AS_OF_FIELD_NUMBER: _ClassVar[int]
    ENVELOPE_FIELD_NUMBER: _ClassVar[int]
    HUNKS_FIELD_NUMBER: _ClassVar[int]
    MORE_HUNKS_FIELD_NUMBER: _ClassVar[int]
    DELIVERY_FIELD_NUMBER: _ClassVar[int]
    kind: str
    severity: str
    path: str
    symbol: str
    facet: str
    source: Source
    text: str
    relevant: bool
    created_at: int
    read: InvalidatedRead
    as_of: int
    envelope: Envelope
    hunks: _containers.RepeatedCompositeFieldContainer[Hunk]
    more_hunks: int
    delivery: str
    def __init__(self, kind: _Optional[str] = ..., severity: _Optional[str] = ..., path: _Optional[str] = ..., symbol: _Optional[str] = ..., facet: _Optional[str] = ..., source: _Optional[_Union[Source, _Mapping]] = ..., text: _Optional[str] = ..., relevant: bool = ..., created_at: _Optional[int] = ..., read: _Optional[_Union[InvalidatedRead, _Mapping]] = ..., as_of: _Optional[int] = ..., envelope: _Optional[_Union[Envelope, _Mapping]] = ..., hunks: _Optional[_Iterable[_Union[Hunk, _Mapping]]] = ..., more_hunks: _Optional[int] = ..., delivery: _Optional[str] = ...) -> None: ...

class Hunk(_message.Message):
    __slots__ = ("path", "header", "lines")
    PATH_FIELD_NUMBER: _ClassVar[int]
    HEADER_FIELD_NUMBER: _ClassVar[int]
    LINES_FIELD_NUMBER: _ClassVar[int]
    path: str
    header: str
    lines: _containers.RepeatedScalarFieldContainer[str]
    def __init__(self, path: _Optional[str] = ..., header: _Optional[str] = ..., lines: _Optional[_Iterable[str]] = ...) -> None: ...

class EnvelopeWho(_message.Message):
    __slots__ = ("agent", "user", "workspace", "branch", "host", "work")
    AGENT_FIELD_NUMBER: _ClassVar[int]
    USER_FIELD_NUMBER: _ClassVar[int]
    WORKSPACE_FIELD_NUMBER: _ClassVar[int]
    BRANCH_FIELD_NUMBER: _ClassVar[int]
    HOST_FIELD_NUMBER: _ClassVar[int]
    WORK_FIELD_NUMBER: _ClassVar[int]
    agent: str
    user: str
    workspace: str
    branch: str
    host: str
    work: str
    def __init__(self, agent: _Optional[str] = ..., user: _Optional[str] = ..., workspace: _Optional[str] = ..., branch: _Optional[str] = ..., host: _Optional[str] = ..., work: _Optional[str] = ...) -> None: ...

class EnvelopeWhy(_message.Message):
    __slots__ = ("task", "commit_message")
    TASK_FIELD_NUMBER: _ClassVar[int]
    COMMIT_MESSAGE_FIELD_NUMBER: _ClassVar[int]
    task: str
    commit_message: str
    def __init__(self, task: _Optional[str] = ..., commit_message: _Optional[str] = ...) -> None: ...

class Touch(_message.Message):
    __slots__ = ("path", "lines", "how", "word")
    PATH_FIELD_NUMBER: _ClassVar[int]
    LINES_FIELD_NUMBER: _ClassVar[int]
    HOW_FIELD_NUMBER: _ClassVar[int]
    WORD_FIELD_NUMBER: _ClassVar[int]
    path: str
    lines: LineRange
    how: str
    word: str
    def __init__(self, path: _Optional[str] = ..., lines: _Optional[_Union[LineRange, _Mapping]] = ..., how: _Optional[str] = ..., word: _Optional[str] = ...) -> None: ...

class Order(_message.Message):
    __slots__ = ("change", "read", "write", "relation")
    CHANGE_FIELD_NUMBER: _ClassVar[int]
    READ_FIELD_NUMBER: _ClassVar[int]
    WRITE_FIELD_NUMBER: _ClassVar[int]
    RELATION_FIELD_NUMBER: _ClassVar[int]
    change: int
    read: int
    write: int
    relation: str
    def __init__(self, change: _Optional[int] = ..., read: _Optional[int] = ..., write: _Optional[int] = ..., relation: _Optional[str] = ...) -> None: ...

class Envelope(_message.Message):
    __slots__ = ("who", "why", "state", "active", "why_you", "order", "merged", "blocks_landing", "todo", "not_on")
    WHO_FIELD_NUMBER: _ClassVar[int]
    WHY_FIELD_NUMBER: _ClassVar[int]
    STATE_FIELD_NUMBER: _ClassVar[int]
    ACTIVE_FIELD_NUMBER: _ClassVar[int]
    WHY_YOU_FIELD_NUMBER: _ClassVar[int]
    ORDER_FIELD_NUMBER: _ClassVar[int]
    MERGED_FIELD_NUMBER: _ClassVar[int]
    BLOCKS_LANDING_FIELD_NUMBER: _ClassVar[int]
    TODO_FIELD_NUMBER: _ClassVar[int]
    NOT_ON_FIELD_NUMBER: _ClassVar[int]
    who: EnvelopeWho
    why: EnvelopeWhy
    state: str
    active: bool
    why_you: _containers.RepeatedCompositeFieldContainer[Touch]
    order: Order
    merged: bool
    blocks_landing: bool
    todo: str
    not_on: str
    def __init__(self, who: _Optional[_Union[EnvelopeWho, _Mapping]] = ..., why: _Optional[_Union[EnvelopeWhy, _Mapping]] = ..., state: _Optional[str] = ..., active: bool = ..., why_you: _Optional[_Iterable[_Union[Touch, _Mapping]]] = ..., order: _Optional[_Union[Order, _Mapping]] = ..., merged: bool = ..., blocks_landing: bool = ..., todo: _Optional[str] = ..., not_on: _Optional[str] = ...) -> None: ...

class TxnLease(_message.Message):
    __slots__ = ("state", "expires_at", "renewed_at")
    STATE_FIELD_NUMBER: _ClassVar[int]
    EXPIRES_AT_FIELD_NUMBER: _ClassVar[int]
    RENEWED_AT_FIELD_NUMBER: _ClassVar[int]
    state: LeaseState
    expires_at: int
    renewed_at: int
    def __init__(self, state: _Optional[_Union[LeaseState, str]] = ..., expires_at: _Optional[int] = ..., renewed_at: _Optional[int] = ...) -> None: ...

class PeerWork(_message.Message):
    __slots__ = ("txn_id", "workspace", "branch", "who")
    TXN_ID_FIELD_NUMBER: _ClassVar[int]
    WORKSPACE_FIELD_NUMBER: _ClassVar[int]
    BRANCH_FIELD_NUMBER: _ClassVar[int]
    WHO_FIELD_NUMBER: _ClassVar[int]
    txn_id: int
    workspace: str
    branch: str
    who: str
    def __init__(self, txn_id: _Optional[int] = ..., workspace: _Optional[str] = ..., branch: _Optional[str] = ..., who: _Optional[str] = ...) -> None: ...

class Green(_message.Message):
    __slots__ = ("at", "command", "after_last_change")
    AT_FIELD_NUMBER: _ClassVar[int]
    COMMAND_FIELD_NUMBER: _ClassVar[int]
    AFTER_LAST_CHANGE_FIELD_NUMBER: _ClassVar[int]
    at: int
    command: str
    after_last_change: bool
    def __init__(self, at: _Optional[int] = ..., command: _Optional[str] = ..., after_last_change: bool = ...) -> None: ...

class PeerVersion(_message.Message):
    __slots__ = ("work", "green", "path", "symbol", "renamed_from", "state", "changed_at", "text", "lines", "file_text", "version")
    WORK_FIELD_NUMBER: _ClassVar[int]
    GREEN_FIELD_NUMBER: _ClassVar[int]
    PATH_FIELD_NUMBER: _ClassVar[int]
    SYMBOL_FIELD_NUMBER: _ClassVar[int]
    RENAMED_FROM_FIELD_NUMBER: _ClassVar[int]
    STATE_FIELD_NUMBER: _ClassVar[int]
    CHANGED_AT_FIELD_NUMBER: _ClassVar[int]
    TEXT_FIELD_NUMBER: _ClassVar[int]
    LINES_FIELD_NUMBER: _ClassVar[int]
    FILE_TEXT_FIELD_NUMBER: _ClassVar[int]
    VERSION_FIELD_NUMBER: _ClassVar[int]
    work: PeerWork
    green: Green
    path: str
    symbol: str
    renamed_from: str
    state: str
    changed_at: float
    text: str
    lines: LineRange
    file_text: str
    version: str
    def __init__(self, work: _Optional[_Union[PeerWork, _Mapping]] = ..., green: _Optional[_Union[Green, _Mapping]] = ..., path: _Optional[str] = ..., symbol: _Optional[str] = ..., renamed_from: _Optional[str] = ..., state: _Optional[str] = ..., changed_at: _Optional[float] = ..., text: _Optional[str] = ..., lines: _Optional[_Union[LineRange, _Mapping]] = ..., file_text: _Optional[str] = ..., version: _Optional[str] = ...) -> None: ...

class LandedWork(_message.Message):
    __slots__ = ("txn_id", "agent", "files")
    TXN_ID_FIELD_NUMBER: _ClassVar[int]
    AGENT_FIELD_NUMBER: _ClassVar[int]
    FILES_FIELD_NUMBER: _ClassVar[int]
    txn_id: int
    agent: str
    files: _containers.RepeatedScalarFieldContainer[str]
    def __init__(self, txn_id: _Optional[int] = ..., agent: _Optional[str] = ..., files: _Optional[_Iterable[str]] = ...) -> None: ...

class AdaptNow(_message.Message):
    __slots__ = ("sig", "returns")
    SIG_FIELD_NUMBER: _ClassVar[int]
    RETURNS_FIELD_NUMBER: _ClassVar[int]
    sig: str
    returns: str
    def __init__(self, sig: _Optional[str] = ..., returns: _Optional[str] = ...) -> None: ...

class AdaptSite(_message.Message):
    __slots__ = ("at", "old")
    AT_FIELD_NUMBER: _ClassVar[int]
    OLD_FIELD_NUMBER: _ClassVar[int]
    at: str
    old: bool
    def __init__(self, at: _Optional[str] = ..., old: bool = ...) -> None: ...

class AdaptCaller(_message.Message):
    __slots__ = ("path", "line", "text")
    PATH_FIELD_NUMBER: _ClassVar[int]
    LINE_FIELD_NUMBER: _ClassVar[int]
    TEXT_FIELD_NUMBER: _ClassVar[int]
    path: str
    line: int
    text: str
    def __init__(self, path: _Optional[str] = ..., line: _Optional[int] = ..., text: _Optional[str] = ...) -> None: ...

class AdaptItem(_message.Message):
    __slots__ = ("symbol", "path", "change", "now", "sites", "callers")
    SYMBOL_FIELD_NUMBER: _ClassVar[int]
    PATH_FIELD_NUMBER: _ClassVar[int]
    CHANGE_FIELD_NUMBER: _ClassVar[int]
    NOW_FIELD_NUMBER: _ClassVar[int]
    SITES_FIELD_NUMBER: _ClassVar[int]
    CALLERS_FIELD_NUMBER: _ClassVar[int]
    symbol: str
    path: str
    change: str
    now: AdaptNow
    sites: _containers.RepeatedCompositeFieldContainer[AdaptSite]
    callers: _containers.RepeatedCompositeFieldContainer[AdaptCaller]
    def __init__(self, symbol: _Optional[str] = ..., path: _Optional[str] = ..., change: _Optional[str] = ..., now: _Optional[_Union[AdaptNow, _Mapping]] = ..., sites: _Optional[_Iterable[_Union[AdaptSite, _Mapping]]] = ..., callers: _Optional[_Iterable[_Union[AdaptCaller, _Mapping]]] = ...) -> None: ...

class SyncMerged(_message.Message):
    __slots__ = ("target", "head", "tip", "fast_forward", "files", "landed", "adapt", "text", "ms")
    TARGET_FIELD_NUMBER: _ClassVar[int]
    FROM_FIELD_NUMBER: _ClassVar[int]
    HEAD_FIELD_NUMBER: _ClassVar[int]
    TIP_FIELD_NUMBER: _ClassVar[int]
    FAST_FORWARD_FIELD_NUMBER: _ClassVar[int]
    FILES_FIELD_NUMBER: _ClassVar[int]
    LANDED_FIELD_NUMBER: _ClassVar[int]
    ADAPT_FIELD_NUMBER: _ClassVar[int]
    TEXT_FIELD_NUMBER: _ClassVar[int]
    MS_FIELD_NUMBER: _ClassVar[int]
    target: str
    head: str
    tip: str
    fast_forward: bool
    files: _containers.RepeatedScalarFieldContainer[str]
    landed: _containers.RepeatedCompositeFieldContainer[LandedWork]
    adapt: _containers.RepeatedCompositeFieldContainer[AdaptItem]
    text: str
    ms: int
    def __init__(self, target: _Optional[str] = ..., head: _Optional[str] = ..., tip: _Optional[str] = ..., fast_forward: bool = ..., files: _Optional[_Iterable[str]] = ..., landed: _Optional[_Iterable[_Union[LandedWork, _Mapping]]] = ..., adapt: _Optional[_Iterable[_Union[AdaptItem, _Mapping]]] = ..., text: _Optional[str] = ..., ms: _Optional[int] = ..., **kwargs) -> None: ...

class SyncSkipped(_message.Message):
    __slots__ = ("reason", "target", "files", "detail", "text", "ms")
    REASON_FIELD_NUMBER: _ClassVar[int]
    TARGET_FIELD_NUMBER: _ClassVar[int]
    FILES_FIELD_NUMBER: _ClassVar[int]
    DETAIL_FIELD_NUMBER: _ClassVar[int]
    TEXT_FIELD_NUMBER: _ClassVar[int]
    MS_FIELD_NUMBER: _ClassVar[int]
    reason: SyncSkipReason
    target: str
    files: _containers.RepeatedScalarFieldContainer[str]
    detail: str
    text: str
    ms: int
    def __init__(self, reason: _Optional[_Union[SyncSkipReason, str]] = ..., target: _Optional[str] = ..., files: _Optional[_Iterable[str]] = ..., detail: _Optional[str] = ..., text: _Optional[str] = ..., ms: _Optional[int] = ...) -> None: ...

class SyncResult(_message.Message):
    __slots__ = ("merged", "skipped")
    MERGED_FIELD_NUMBER: _ClassVar[int]
    SKIPPED_FIELD_NUMBER: _ClassVar[int]
    merged: SyncMerged
    skipped: SyncSkipped
    def __init__(self, merged: _Optional[_Union[SyncMerged, _Mapping]] = ..., skipped: _Optional[_Union[SyncSkipped, _Mapping]] = ...) -> None: ...

class FindingOther(_message.Message):
    __slots__ = ("commits", "txn_id", "session_id", "workspace")
    COMMITS_FIELD_NUMBER: _ClassVar[int]
    TXN_ID_FIELD_NUMBER: _ClassVar[int]
    SESSION_ID_FIELD_NUMBER: _ClassVar[int]
    WORKSPACE_FIELD_NUMBER: _ClassVar[int]
    commits: _containers.RepeatedScalarFieldContainer[str]
    txn_id: int
    session_id: str
    workspace: str
    def __init__(self, commits: _Optional[_Iterable[str]] = ..., txn_id: _Optional[int] = ..., session_id: _Optional[str] = ..., workspace: _Optional[str] = ...) -> None: ...

class Caller(_message.Message):
    __slots__ = ("path", "line", "text")
    PATH_FIELD_NUMBER: _ClassVar[int]
    LINE_FIELD_NUMBER: _ClassVar[int]
    TEXT_FIELD_NUMBER: _ClassVar[int]
    path: str
    line: int
    text: str
    def __init__(self, path: _Optional[str] = ..., line: _Optional[int] = ..., text: _Optional[str] = ...) -> None: ...

class Finding(_message.Message):
    __slots__ = ("kind", "severity", "txn_id", "path", "lines", "other_lines", "precision", "live", "other", "message", "symbols", "def_path", "callers", "direction", "violation", "level", "diff")
    KIND_FIELD_NUMBER: _ClassVar[int]
    SEVERITY_FIELD_NUMBER: _ClassVar[int]
    TXN_ID_FIELD_NUMBER: _ClassVar[int]
    PATH_FIELD_NUMBER: _ClassVar[int]
    LINES_FIELD_NUMBER: _ClassVar[int]
    OTHER_LINES_FIELD_NUMBER: _ClassVar[int]
    PRECISION_FIELD_NUMBER: _ClassVar[int]
    LIVE_FIELD_NUMBER: _ClassVar[int]
    OTHER_FIELD_NUMBER: _ClassVar[int]
    MESSAGE_FIELD_NUMBER: _ClassVar[int]
    SYMBOLS_FIELD_NUMBER: _ClassVar[int]
    DEF_PATH_FIELD_NUMBER: _ClassVar[int]
    CALLERS_FIELD_NUMBER: _ClassVar[int]
    DIRECTION_FIELD_NUMBER: _ClassVar[int]
    VIOLATION_FIELD_NUMBER: _ClassVar[int]
    LEVEL_FIELD_NUMBER: _ClassVar[int]
    DIFF_FIELD_NUMBER: _ClassVar[int]
    kind: str
    severity: str
    txn_id: int
    path: str
    lines: LineRange
    other_lines: LineRange
    precision: str
    live: bool
    other: FindingOther
    message: str
    symbols: _containers.RepeatedScalarFieldContainer[str]
    def_path: str
    callers: _containers.RepeatedCompositeFieldContainer[Caller]
    direction: str
    violation: str
    level: str
    diff: _containers.RepeatedScalarFieldContainer[str]
    def __init__(self, kind: _Optional[str] = ..., severity: _Optional[str] = ..., txn_id: _Optional[int] = ..., path: _Optional[str] = ..., lines: _Optional[_Union[LineRange, _Mapping]] = ..., other_lines: _Optional[_Union[LineRange, _Mapping]] = ..., precision: _Optional[str] = ..., live: bool = ..., other: _Optional[_Union[FindingOther, _Mapping]] = ..., message: _Optional[str] = ..., symbols: _Optional[_Iterable[str]] = ..., def_path: _Optional[str] = ..., callers: _Optional[_Iterable[_Union[Caller, _Mapping]]] = ..., direction: _Optional[str] = ..., violation: _Optional[str] = ..., level: _Optional[str] = ..., diff: _Optional[_Iterable[str]] = ...) -> None: ...

class CheckRun(_message.Message):
    __slots__ = ("command", "source", "ok", "code", "ms", "timed_out", "output")
    COMMAND_FIELD_NUMBER: _ClassVar[int]
    SOURCE_FIELD_NUMBER: _ClassVar[int]
    OK_FIELD_NUMBER: _ClassVar[int]
    CODE_FIELD_NUMBER: _ClassVar[int]
    MS_FIELD_NUMBER: _ClassVar[int]
    TIMED_OUT_FIELD_NUMBER: _ClassVar[int]
    OUTPUT_FIELD_NUMBER: _ClassVar[int]
    command: str
    source: str
    ok: bool
    code: int
    ms: int
    timed_out: bool
    output: str
    def __init__(self, command: _Optional[str] = ..., source: _Optional[str] = ..., ok: bool = ..., code: _Optional[int] = ..., ms: _Optional[int] = ..., timed_out: bool = ..., output: _Optional[str] = ...) -> None: ...

class Held(_message.Message):
    __slots__ = ("commit", "subject", "why")
    COMMIT_FIELD_NUMBER: _ClassVar[int]
    SUBJECT_FIELD_NUMBER: _ClassVar[int]
    WHY_FIELD_NUMBER: _ClassVar[int]
    commit: str
    subject: str
    why: str
    def __init__(self, commit: _Optional[str] = ..., subject: _Optional[str] = ..., why: _Optional[str] = ...) -> None: ...

class ReadVersion(_message.Message):
    __slots__ = ("lines_checked", "uses")
    LINES_CHECKED_FIELD_NUMBER: _ClassVar[int]
    USES_FIELD_NUMBER: _ClassVar[int]
    lines_checked: int
    uses: int
    def __init__(self, lines_checked: _Optional[int] = ..., uses: _Optional[int] = ...) -> None: ...

class AlreadyLanded(_message.Message):
    __slots__ = ("by", "at", "commit")
    BY_FIELD_NUMBER: _ClassVar[int]
    AT_FIELD_NUMBER: _ClassVar[int]
    COMMIT_FIELD_NUMBER: _ClassVar[int]
    by: str
    at: int
    commit: str
    def __init__(self, by: _Optional[str] = ..., at: _Optional[int] = ..., commit: _Optional[str] = ...) -> None: ...

class PreparedInfo(_message.Message):
    __slots__ = ("base", "moved")
    BASE_FIELD_NUMBER: _ClassVar[int]
    MOVED_FIELD_NUMBER: _ClassVar[int]
    base: str
    moved: bool
    def __init__(self, base: _Optional[str] = ..., moved: bool = ...) -> None: ...

class ForeignCommit(_message.Message):
    __slots__ = ("sha", "subject")
    SHA_FIELD_NUMBER: _ClassVar[int]
    SUBJECT_FIELD_NUMBER: _ClassVar[int]
    sha: str
    subject: str
    def __init__(self, sha: _Optional[str] = ..., subject: _Optional[str] = ...) -> None: ...

class ForeignBase(_message.Message):
    __slots__ = ("base", "commits")
    BASE_FIELD_NUMBER: _ClassVar[int]
    COMMITS_FIELD_NUMBER: _ClassVar[int]
    FROM_FIELD_NUMBER: _ClassVar[int]
    base: str
    commits: _containers.RepeatedCompositeFieldContainer[ForeignCommit]
    def __init__(self, base: _Optional[str] = ..., commits: _Optional[_Iterable[_Union[ForeignCommit, _Mapping]]] = ..., **kwargs) -> None: ...

class LandResult(_message.Message):
    __slots__ = ("txn_id", "branch", "target", "result", "reason", "blocking", "below_threshold", "checks", "attempts", "target_tip", "candidate", "notified", "resolved", "waits_for", "reserved", "landed_checkpoints", "held", "validated_at", "read_version", "adopted", "foreign_base", "prepared", "reads_recorded", "summary", "already_landed")
    TXN_ID_FIELD_NUMBER: _ClassVar[int]
    BRANCH_FIELD_NUMBER: _ClassVar[int]
    TARGET_FIELD_NUMBER: _ClassVar[int]
    RESULT_FIELD_NUMBER: _ClassVar[int]
    REASON_FIELD_NUMBER: _ClassVar[int]
    BLOCKING_FIELD_NUMBER: _ClassVar[int]
    BELOW_THRESHOLD_FIELD_NUMBER: _ClassVar[int]
    CHECKS_FIELD_NUMBER: _ClassVar[int]
    ATTEMPTS_FIELD_NUMBER: _ClassVar[int]
    TARGET_TIP_FIELD_NUMBER: _ClassVar[int]
    CANDIDATE_FIELD_NUMBER: _ClassVar[int]
    NOTIFIED_FIELD_NUMBER: _ClassVar[int]
    RESOLVED_FIELD_NUMBER: _ClassVar[int]
    WAITS_FOR_FIELD_NUMBER: _ClassVar[int]
    RESERVED_FIELD_NUMBER: _ClassVar[int]
    LANDED_CHECKPOINTS_FIELD_NUMBER: _ClassVar[int]
    HELD_FIELD_NUMBER: _ClassVar[int]
    VALIDATED_AT_FIELD_NUMBER: _ClassVar[int]
    READ_VERSION_FIELD_NUMBER: _ClassVar[int]
    ADOPTED_FIELD_NUMBER: _ClassVar[int]
    FOREIGN_BASE_FIELD_NUMBER: _ClassVar[int]
    PREPARED_FIELD_NUMBER: _ClassVar[int]
    READS_RECORDED_FIELD_NUMBER: _ClassVar[int]
    SUMMARY_FIELD_NUMBER: _ClassVar[int]
    ALREADY_LANDED_FIELD_NUMBER: _ClassVar[int]
    txn_id: int
    branch: str
    target: str
    result: LandOutcome
    reason: str
    blocking: _containers.RepeatedCompositeFieldContainer[Finding]
    below_threshold: int
    checks: _containers.RepeatedCompositeFieldContainer[CheckRun]
    attempts: int
    target_tip: str
    candidate: str
    notified: int
    resolved: _containers.RepeatedScalarFieldContainer[str]
    waits_for: _containers.RepeatedScalarFieldContainer[int]
    reserved: _containers.RepeatedScalarFieldContainer[str]
    landed_checkpoints: _containers.RepeatedScalarFieldContainer[str]
    held: _containers.RepeatedCompositeFieldContainer[Held]
    validated_at: _containers.RepeatedScalarFieldContainer[str]
    read_version: ReadVersion
    adopted: str
    foreign_base: ForeignBase
    prepared: PreparedInfo
    reads_recorded: bool
    summary: str
    already_landed: AlreadyLanded
    def __init__(self, txn_id: _Optional[int] = ..., branch: _Optional[str] = ..., target: _Optional[str] = ..., result: _Optional[_Union[LandOutcome, str]] = ..., reason: _Optional[str] = ..., blocking: _Optional[_Iterable[_Union[Finding, _Mapping]]] = ..., below_threshold: _Optional[int] = ..., checks: _Optional[_Iterable[_Union[CheckRun, _Mapping]]] = ..., attempts: _Optional[int] = ..., target_tip: _Optional[str] = ..., candidate: _Optional[str] = ..., notified: _Optional[int] = ..., resolved: _Optional[_Iterable[str]] = ..., waits_for: _Optional[_Iterable[int]] = ..., reserved: _Optional[_Iterable[str]] = ..., landed_checkpoints: _Optional[_Iterable[str]] = ..., held: _Optional[_Iterable[_Union[Held, _Mapping]]] = ..., validated_at: _Optional[_Iterable[str]] = ..., read_version: _Optional[_Union[ReadVersion, _Mapping]] = ..., adopted: _Optional[str] = ..., foreign_base: _Optional[_Union[ForeignBase, _Mapping]] = ..., prepared: _Optional[_Union[PreparedInfo, _Mapping]] = ..., reads_recorded: bool = ..., summary: _Optional[str] = ..., already_landed: _Optional[_Union[AlreadyLanded, _Mapping]] = ...) -> None: ...
