from google.protobuf import struct_pb2 as _struct_pb2
from mascc.v1 import error_pb2 as _error_pb2
from mascc.v1 import events_pb2 as _events_pb2
from mascc.v1 import txn_pb2 as _txn_pb2
from mascc.v1 import watch_pb2 as _watch_pb2
from google.protobuf.internal import containers as _containers
from google.protobuf import descriptor as _descriptor
from google.protobuf import message as _message
from collections.abc import Iterable as _Iterable, Mapping as _Mapping
from typing import ClassVar as _ClassVar, Optional as _Optional, Union as _Union

DESCRIPTOR: _descriptor.FileDescriptor

class ResponseHeader(_message.Message):
    __slots__ = ("revision",)
    REVISION_FIELD_NUMBER: _ClassVar[int]
    revision: int
    def __init__(self, revision: _Optional[int] = ...) -> None: ...

class ConnectionOptions(_message.Message):
    __slots__ = ("repo", "policy", "policy_files", "client")
    REPO_FIELD_NUMBER: _ClassVar[int]
    POLICY_FIELD_NUMBER: _ClassVar[int]
    POLICY_FILES_FIELD_NUMBER: _ClassVar[int]
    CLIENT_FIELD_NUMBER: _ClassVar[int]
    repo: str
    policy: _struct_pb2.Struct
    policy_files: bool
    client: str
    def __init__(self, repo: _Optional[str] = ..., policy: _Optional[_Union[_struct_pb2.Struct, _Mapping]] = ..., policy_files: bool = ..., client: _Optional[str] = ...) -> None: ...

class OpenRequest(_message.Message):
    __slots__ = ("options",)
    OPTIONS_FIELD_NUMBER: _ClassVar[int]
    options: ConnectionOptions
    def __init__(self, options: _Optional[_Union[ConnectionOptions, _Mapping]] = ...) -> None: ...

class OpenResponse(_message.Message):
    __slots__ = ("header", "server", "version", "store", "pid", "user", "serving_since")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    SERVER_FIELD_NUMBER: _ClassVar[int]
    VERSION_FIELD_NUMBER: _ClassVar[int]
    STORE_FIELD_NUMBER: _ClassVar[int]
    PID_FIELD_NUMBER: _ClassVar[int]
    USER_FIELD_NUMBER: _ClassVar[int]
    SERVING_SINCE_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    server: str
    version: str
    store: str
    pid: int
    user: str
    serving_since: int
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., server: _Optional[str] = ..., version: _Optional[str] = ..., store: _Optional[str] = ..., pid: _Optional[int] = ..., user: _Optional[str] = ..., serving_since: _Optional[int] = ...) -> None: ...

class WorkspaceLocator(_message.Message):
    __slots__ = ("kind", "locator")
    KIND_FIELD_NUMBER: _ClassVar[int]
    LOCATOR_FIELD_NUMBER: _ClassVar[int]
    kind: str
    locator: str
    def __init__(self, kind: _Optional[str] = ..., locator: _Optional[str] = ...) -> None: ...

class BeginRequest(_message.Message):
    __slots__ = ("workspace_id", "locate", "agent", "task", "session", "owner")
    WORKSPACE_ID_FIELD_NUMBER: _ClassVar[int]
    LOCATE_FIELD_NUMBER: _ClassVar[int]
    AGENT_FIELD_NUMBER: _ClassVar[int]
    TASK_FIELD_NUMBER: _ClassVar[int]
    SESSION_FIELD_NUMBER: _ClassVar[int]
    OWNER_FIELD_NUMBER: _ClassVar[int]
    workspace_id: str
    locate: WorkspaceLocator
    agent: str
    task: str
    session: str
    owner: str
    def __init__(self, workspace_id: _Optional[str] = ..., locate: _Optional[_Union[WorkspaceLocator, _Mapping]] = ..., agent: _Optional[str] = ..., task: _Optional[str] = ..., session: _Optional[str] = ..., owner: _Optional[str] = ...) -> None: ...

class BeginResponse(_message.Message):
    __slots__ = ("header", "txn")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    TXN_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    txn: _txn_pb2.TxnHandle
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., txn: _Optional[_Union[_txn_pb2.TxnHandle, _Mapping]] = ...) -> None: ...

class ObserveRequest(_message.Message):
    __slots__ = ("txn", "observation")
    TXN_FIELD_NUMBER: _ClassVar[int]
    OBSERVATION_FIELD_NUMBER: _ClassVar[int]
    txn: _txn_pb2.TxnHandle
    observation: _txn_pb2.Observation
    def __init__(self, txn: _Optional[_Union[_txn_pb2.TxnHandle, _Mapping]] = ..., observation: _Optional[_Union[_txn_pb2.Observation, _Mapping]] = ...) -> None: ...

class ObserveResponse(_message.Message):
    __slots__ = ("header", "txn_id", "sync", "sync_error")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    TXN_ID_FIELD_NUMBER: _ClassVar[int]
    SYNC_FIELD_NUMBER: _ClassVar[int]
    SYNC_ERROR_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    txn_id: int
    sync: _txn_pb2.SyncResult
    sync_error: _error_pb2.MasccError
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., txn_id: _Optional[int] = ..., sync: _Optional[_Union[_txn_pb2.SyncResult, _Mapping]] = ..., sync_error: _Optional[_Union[_error_pb2.MasccError, _Mapping]] = ...) -> None: ...

class InvalidationsRequest(_message.Message):
    __slots__ = ("txn", "filter", "digest", "silent")
    TXN_FIELD_NUMBER: _ClassVar[int]
    FILTER_FIELD_NUMBER: _ClassVar[int]
    DIGEST_FIELD_NUMBER: _ClassVar[int]
    SILENT_FIELD_NUMBER: _ClassVar[int]
    txn: _txn_pb2.TxnHandle
    filter: WarningFilter
    digest: bool
    silent: bool
    def __init__(self, txn: _Optional[_Union[_txn_pb2.TxnHandle, _Mapping]] = ..., filter: _Optional[_Union[WarningFilter, _Mapping]] = ..., digest: bool = ..., silent: bool = ...) -> None: ...

class WarningFilter(_message.Message):
    __slots__ = ("paths", "names", "kinds")
    PATHS_FIELD_NUMBER: _ClassVar[int]
    NAMES_FIELD_NUMBER: _ClassVar[int]
    KINDS_FIELD_NUMBER: _ClassVar[int]
    paths: _containers.RepeatedScalarFieldContainer[str]
    names: _containers.RepeatedScalarFieldContainer[str]
    kinds: _containers.RepeatedScalarFieldContainer[str]
    def __init__(self, paths: _Optional[_Iterable[str]] = ..., names: _Optional[_Iterable[str]] = ..., kinds: _Optional[_Iterable[str]] = ...) -> None: ...

class InvalidationsResponse(_message.Message):
    __slots__ = ("header", "warnings", "more", "as_of", "held", "no_commands")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    WARNINGS_FIELD_NUMBER: _ClassVar[int]
    MORE_FIELD_NUMBER: _ClassVar[int]
    AS_OF_FIELD_NUMBER: _ClassVar[int]
    HELD_FIELD_NUMBER: _ClassVar[int]
    NO_COMMANDS_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    warnings: _containers.RepeatedCompositeFieldContainer[_txn_pb2.Warning]
    more: int
    as_of: int
    held: str
    no_commands: bool
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., warnings: _Optional[_Iterable[_Union[_txn_pb2.Warning, _Mapping]]] = ..., more: _Optional[int] = ..., as_of: _Optional[int] = ..., held: _Optional[str] = ..., no_commands: bool = ...) -> None: ...

class ReadRequest(_message.Message):
    __slots__ = ("txn", "target", "isolation")
    TXN_FIELD_NUMBER: _ClassVar[int]
    TARGET_FIELD_NUMBER: _ClassVar[int]
    ISOLATION_FIELD_NUMBER: _ClassVar[int]
    txn: _txn_pb2.TxnHandle
    target: str
    isolation: str
    def __init__(self, txn: _Optional[_Union[_txn_pb2.TxnHandle, _Mapping]] = ..., target: _Optional[str] = ..., isolation: _Optional[str] = ...) -> None: ...

class ReadResponse(_message.Message):
    __slots__ = ("header", "target", "kind", "path", "peers", "text")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    TARGET_FIELD_NUMBER: _ClassVar[int]
    KIND_FIELD_NUMBER: _ClassVar[int]
    PATH_FIELD_NUMBER: _ClassVar[int]
    PEERS_FIELD_NUMBER: _ClassVar[int]
    TEXT_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    target: str
    kind: str
    path: str
    peers: _containers.RepeatedCompositeFieldContainer[_txn_pb2.PeerVersion]
    text: str
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., target: _Optional[str] = ..., kind: _Optional[str] = ..., path: _Optional[str] = ..., peers: _Optional[_Iterable[_Union[_txn_pb2.PeerVersion, _Mapping]]] = ..., text: _Optional[str] = ...) -> None: ...

class SyncRequest(_message.Message):
    __slots__ = ("txn",)
    TXN_FIELD_NUMBER: _ClassVar[int]
    txn: _txn_pb2.TxnHandle
    def __init__(self, txn: _Optional[_Union[_txn_pb2.TxnHandle, _Mapping]] = ...) -> None: ...

class SyncResponse(_message.Message):
    __slots__ = ("header", "result")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    RESULT_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    result: _txn_pb2.SyncResult
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., result: _Optional[_Union[_txn_pb2.SyncResult, _Mapping]] = ...) -> None: ...

class ValidateRequest(_message.Message):
    __slots__ = ("txn", "target", "live")
    TXN_FIELD_NUMBER: _ClassVar[int]
    TARGET_FIELD_NUMBER: _ClassVar[int]
    LIVE_FIELD_NUMBER: _ClassVar[int]
    txn: _txn_pb2.TxnHandle
    target: str
    live: bool
    def __init__(self, txn: _Optional[_Union[_txn_pb2.TxnHandle, _Mapping]] = ..., target: _Optional[str] = ..., live: bool = ...) -> None: ...

class ValidateResponse(_message.Message):
    __slots__ = ("header", "findings")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    FINDINGS_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    findings: _containers.RepeatedCompositeFieldContainer[_txn_pb2.Finding]
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., findings: _Optional[_Iterable[_Union[_txn_pb2.Finding, _Mapping]]] = ...) -> None: ...

class PrepareRequest(_message.Message):
    __slots__ = ("txn", "target")
    TXN_FIELD_NUMBER: _ClassVar[int]
    TARGET_FIELD_NUMBER: _ClassVar[int]
    txn: _txn_pb2.TxnHandle
    target: str
    def __init__(self, txn: _Optional[_Union[_txn_pb2.TxnHandle, _Mapping]] = ..., target: _Optional[str] = ...) -> None: ...

class PrepareResponse(_message.Message):
    __slots__ = ("header", "txn_id", "prepared", "target", "base", "blocking", "findings", "reads_recorded", "summary")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    TXN_ID_FIELD_NUMBER: _ClassVar[int]
    PREPARED_FIELD_NUMBER: _ClassVar[int]
    TARGET_FIELD_NUMBER: _ClassVar[int]
    BASE_FIELD_NUMBER: _ClassVar[int]
    BLOCKING_FIELD_NUMBER: _ClassVar[int]
    FINDINGS_FIELD_NUMBER: _ClassVar[int]
    READS_RECORDED_FIELD_NUMBER: _ClassVar[int]
    SUMMARY_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    txn_id: int
    prepared: bool
    target: str
    base: str
    blocking: _containers.RepeatedCompositeFieldContainer[_txn_pb2.Finding]
    findings: _containers.RepeatedCompositeFieldContainer[_txn_pb2.Finding]
    reads_recorded: bool
    summary: str
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., txn_id: _Optional[int] = ..., prepared: bool = ..., target: _Optional[str] = ..., base: _Optional[str] = ..., blocking: _Optional[_Iterable[_Union[_txn_pb2.Finding, _Mapping]]] = ..., findings: _Optional[_Iterable[_Union[_txn_pb2.Finding, _Mapping]]] = ..., reads_recorded: bool = ..., summary: _Optional[str] = ...) -> None: ...

class CommitExpect(_message.Message):
    __slots__ = ("target_tip", "revision")
    TARGET_TIP_FIELD_NUMBER: _ClassVar[int]
    REVISION_FIELD_NUMBER: _ClassVar[int]
    target_tip: str
    revision: int
    def __init__(self, target_tip: _Optional[str] = ..., revision: _Optional[int] = ...) -> None: ...

class CommitRequest(_message.Message):
    __slots__ = ("txn", "target", "force", "dry_run", "accept", "max_attempts", "no_defer", "expect")
    TXN_FIELD_NUMBER: _ClassVar[int]
    TARGET_FIELD_NUMBER: _ClassVar[int]
    FORCE_FIELD_NUMBER: _ClassVar[int]
    DRY_RUN_FIELD_NUMBER: _ClassVar[int]
    ACCEPT_FIELD_NUMBER: _ClassVar[int]
    MAX_ATTEMPTS_FIELD_NUMBER: _ClassVar[int]
    NO_DEFER_FIELD_NUMBER: _ClassVar[int]
    EXPECT_FIELD_NUMBER: _ClassVar[int]
    txn: _txn_pb2.TxnHandle
    target: str
    force: bool
    dry_run: bool
    accept: _containers.RepeatedScalarFieldContainer[str]
    max_attempts: int
    no_defer: bool
    expect: CommitExpect
    def __init__(self, txn: _Optional[_Union[_txn_pb2.TxnHandle, _Mapping]] = ..., target: _Optional[str] = ..., force: bool = ..., dry_run: bool = ..., accept: _Optional[_Iterable[str]] = ..., max_attempts: _Optional[int] = ..., no_defer: bool = ..., expect: _Optional[_Union[CommitExpect, _Mapping]] = ...) -> None: ...

class CommitResponse(_message.Message):
    __slots__ = ("header", "result")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    RESULT_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    result: _txn_pb2.LandResult
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., result: _Optional[_Union[_txn_pb2.LandResult, _Mapping]] = ...) -> None: ...

class AbortRequest(_message.Message):
    __slots__ = ("txn", "reason", "redo")
    TXN_FIELD_NUMBER: _ClassVar[int]
    REASON_FIELD_NUMBER: _ClassVar[int]
    REDO_FIELD_NUMBER: _ClassVar[int]
    txn: _txn_pb2.TxnHandle
    reason: str
    redo: bool
    def __init__(self, txn: _Optional[_Union[_txn_pb2.TxnHandle, _Mapping]] = ..., reason: _Optional[str] = ..., redo: bool = ...) -> None: ...

class AbortResponse(_message.Message):
    __slots__ = ("header", "txn_id", "released", "readers_warned")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    TXN_ID_FIELD_NUMBER: _ClassVar[int]
    RELEASED_FIELD_NUMBER: _ClassVar[int]
    READERS_WARNED_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    txn_id: int
    released: bool
    readers_warned: _containers.RepeatedScalarFieldContainer[int]
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., txn_id: _Optional[int] = ..., released: bool = ..., readers_warned: _Optional[_Iterable[int]] = ...) -> None: ...

class TxnLeaseRequest(_message.Message):
    __slots__ = ("txn",)
    TXN_FIELD_NUMBER: _ClassVar[int]
    txn: _txn_pb2.TxnHandle
    def __init__(self, txn: _Optional[_Union[_txn_pb2.TxnHandle, _Mapping]] = ...) -> None: ...

class TxnLeaseResponse(_message.Message):
    __slots__ = ("header", "lease")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    LEASE_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    lease: _txn_pb2.TxnLease
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., lease: _Optional[_Union[_txn_pb2.TxnLease, _Mapping]] = ...) -> None: ...

class WatchRequest(_message.Message):
    __slots__ = ("from_revision", "txns", "events", "filter")
    FROM_REVISION_FIELD_NUMBER: _ClassVar[int]
    TXNS_FIELD_NUMBER: _ClassVar[int]
    EVENTS_FIELD_NUMBER: _ClassVar[int]
    FILTER_FIELD_NUMBER: _ClassVar[int]
    from_revision: int
    txns: _containers.RepeatedScalarFieldContainer[int]
    events: _containers.RepeatedScalarFieldContainer[str]
    filter: WarningFilter
    def __init__(self, from_revision: _Optional[int] = ..., txns: _Optional[_Iterable[int]] = ..., events: _Optional[_Iterable[str]] = ..., filter: _Optional[_Union[WarningFilter, _Mapping]] = ...) -> None: ...

class WatchCreated(_message.Message):
    __slots__ = ("watch_id", "from_revision", "from_current")
    WATCH_ID_FIELD_NUMBER: _ClassVar[int]
    FROM_REVISION_FIELD_NUMBER: _ClassVar[int]
    FROM_CURRENT_FIELD_NUMBER: _ClassVar[int]
    watch_id: str
    from_revision: int
    from_current: bool
    def __init__(self, watch_id: _Optional[str] = ..., from_revision: _Optional[int] = ..., from_current: bool = ...) -> None: ...

class WatchCompacted(_message.Message):
    __slots__ = ("compact_revision",)
    COMPACT_REVISION_FIELD_NUMBER: _ClassVar[int]
    compact_revision: int
    def __init__(self, compact_revision: _Optional[int] = ...) -> None: ...

class WatchResponse(_message.Message):
    __slots__ = ("header", "created", "event", "compacted")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    CREATED_FIELD_NUMBER: _ClassVar[int]
    EVENT_FIELD_NUMBER: _ClassVar[int]
    COMPACTED_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    created: WatchCreated
    event: _watch_pb2.WatchEvent
    compacted: WatchCompacted
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., created: _Optional[_Union[WatchCreated, _Mapping]] = ..., event: _Optional[_Union[_watch_pb2.WatchEvent, _Mapping]] = ..., compacted: _Optional[_Union[WatchCompacted, _Mapping]] = ...) -> None: ...

class LeaseGrantRequest(_message.Message):
    __slots__ = ("session", "ttl")
    SESSION_FIELD_NUMBER: _ClassVar[int]
    TTL_FIELD_NUMBER: _ClassVar[int]
    session: str
    ttl: float
    def __init__(self, session: _Optional[str] = ..., ttl: _Optional[float] = ...) -> None: ...

class LeaseGrantResponse(_message.Message):
    __slots__ = ("header", "lease", "ttl", "session")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    LEASE_FIELD_NUMBER: _ClassVar[int]
    TTL_FIELD_NUMBER: _ClassVar[int]
    SESSION_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    lease: int
    ttl: float
    session: str
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., lease: _Optional[int] = ..., ttl: _Optional[float] = ..., session: _Optional[str] = ...) -> None: ...

class LeaseKeepAliveRequest(_message.Message):
    __slots__ = ("lease",)
    LEASE_FIELD_NUMBER: _ClassVar[int]
    lease: int
    def __init__(self, lease: _Optional[int] = ...) -> None: ...

class LeaseKeepAliveResponse(_message.Message):
    __slots__ = ("header", "lease", "ttl")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    LEASE_FIELD_NUMBER: _ClassVar[int]
    TTL_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    lease: int
    ttl: float
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., lease: _Optional[int] = ..., ttl: _Optional[float] = ...) -> None: ...

class LeaseRevokeRequest(_message.Message):
    __slots__ = ("lease",)
    LEASE_FIELD_NUMBER: _ClassVar[int]
    lease: int
    def __init__(self, lease: _Optional[int] = ...) -> None: ...

class LeaseRevokeResponse(_message.Message):
    __slots__ = ("header", "lease", "expired")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    LEASE_FIELD_NUMBER: _ClassVar[int]
    EXPIRED_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    lease: int
    expired: _containers.RepeatedScalarFieldContainer[int]
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., lease: _Optional[int] = ..., expired: _Optional[_Iterable[int]] = ...) -> None: ...

class StatusRequest(_message.Message):
    __slots__ = ()
    def __init__(self) -> None: ...

class LeaseInfo(_message.Message):
    __slots__ = ("lease", "session", "ttl", "left")
    LEASE_FIELD_NUMBER: _ClassVar[int]
    SESSION_FIELD_NUMBER: _ClassVar[int]
    TTL_FIELD_NUMBER: _ClassVar[int]
    LEFT_FIELD_NUMBER: _ClassVar[int]
    lease: int
    session: str
    ttl: float
    left: float
    def __init__(self, lease: _Optional[int] = ..., session: _Optional[str] = ..., ttl: _Optional[float] = ..., left: _Optional[float] = ...) -> None: ...

class StatusResponse(_message.Message):
    __slots__ = ("header", "server", "version", "pid", "store", "connections", "hooks", "watches", "events", "compact_revision", "leases", "grpc_calls", "grpc_connections")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    SERVER_FIELD_NUMBER: _ClassVar[int]
    VERSION_FIELD_NUMBER: _ClassVar[int]
    PID_FIELD_NUMBER: _ClassVar[int]
    STORE_FIELD_NUMBER: _ClassVar[int]
    CONNECTIONS_FIELD_NUMBER: _ClassVar[int]
    HOOKS_FIELD_NUMBER: _ClassVar[int]
    WATCHES_FIELD_NUMBER: _ClassVar[int]
    EVENTS_FIELD_NUMBER: _ClassVar[int]
    COMPACT_REVISION_FIELD_NUMBER: _ClassVar[int]
    LEASES_FIELD_NUMBER: _ClassVar[int]
    GRPC_CALLS_FIELD_NUMBER: _ClassVar[int]
    GRPC_CONNECTIONS_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    server: str
    version: str
    pid: int
    store: str
    connections: int
    hooks: int
    watches: int
    events: int
    compact_revision: int
    leases: _containers.RepeatedCompositeFieldContainer[LeaseInfo]
    grpc_calls: int
    grpc_connections: int
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., server: _Optional[str] = ..., version: _Optional[str] = ..., pid: _Optional[int] = ..., store: _Optional[str] = ..., connections: _Optional[int] = ..., hooks: _Optional[int] = ..., watches: _Optional[int] = ..., events: _Optional[int] = ..., compact_revision: _Optional[int] = ..., leases: _Optional[_Iterable[_Union[LeaseInfo, _Mapping]]] = ..., grpc_calls: _Optional[int] = ..., grpc_connections: _Optional[int] = ...) -> None: ...

class RevisionRequest(_message.Message):
    __slots__ = ()
    def __init__(self) -> None: ...

class StateRequest(_message.Message):
    __slots__ = ("work", "level", "as_user")
    WORK_FIELD_NUMBER: _ClassVar[int]
    LEVEL_FIELD_NUMBER: _ClassVar[int]
    AS_USER_FIELD_NUMBER: _ClassVar[int]
    work: str
    level: str
    as_user: str
    def __init__(self, work: _Optional[str] = ..., level: _Optional[str] = ..., as_user: _Optional[str] = ...) -> None: ...

class StateResponse(_message.Message):
    __slots__ = ("header", "states")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    STATES_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    states: _containers.RepeatedCompositeFieldContainer[_struct_pb2.Struct]
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., states: _Optional[_Iterable[_Union[_struct_pb2.Struct, _Mapping]]] = ...) -> None: ...

class ReloadPolicyRequest(_message.Message):
    __slots__ = ()
    def __init__(self) -> None: ...

class ReloadPolicyResponse(_message.Message):
    __slots__ = ("header", "changed", "keys", "at_once", "new_work", "summary", "profile", "policy", "before", "after")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    CHANGED_FIELD_NUMBER: _ClassVar[int]
    KEYS_FIELD_NUMBER: _ClassVar[int]
    AT_ONCE_FIELD_NUMBER: _ClassVar[int]
    NEW_WORK_FIELD_NUMBER: _ClassVar[int]
    SUMMARY_FIELD_NUMBER: _ClassVar[int]
    PROFILE_FIELD_NUMBER: _ClassVar[int]
    POLICY_FIELD_NUMBER: _ClassVar[int]
    BEFORE_FIELD_NUMBER: _ClassVar[int]
    AFTER_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    changed: bool
    keys: _containers.RepeatedScalarFieldContainer[str]
    at_once: _containers.RepeatedScalarFieldContainer[str]
    new_work: _containers.RepeatedScalarFieldContainer[str]
    summary: str
    profile: str
    policy: _struct_pb2.Struct
    before: _struct_pb2.Struct
    after: _struct_pb2.Struct
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., changed: bool = ..., keys: _Optional[_Iterable[str]] = ..., at_once: _Optional[_Iterable[str]] = ..., new_work: _Optional[_Iterable[str]] = ..., summary: _Optional[str] = ..., profile: _Optional[str] = ..., policy: _Optional[_Union[_struct_pb2.Struct, _Mapping]] = ..., before: _Optional[_Union[_struct_pb2.Struct, _Mapping]] = ..., after: _Optional[_Union[_struct_pb2.Struct, _Mapping]] = ...) -> None: ...

class RevisionResponse(_message.Message):
    __slots__ = ("header",)
    HEADER_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ...) -> None: ...

class HookRequest(_message.Message):
    __slots__ = ("args", "input", "cwd", "env", "elapsed", "identity")
    class IdentityEntry(_message.Message):
        __slots__ = ("key", "value")
        KEY_FIELD_NUMBER: _ClassVar[int]
        VALUE_FIELD_NUMBER: _ClassVar[int]
        key: str
        value: str
        def __init__(self, key: _Optional[str] = ..., value: _Optional[str] = ...) -> None: ...
    ARGS_FIELD_NUMBER: _ClassVar[int]
    INPUT_FIELD_NUMBER: _ClassVar[int]
    CWD_FIELD_NUMBER: _ClassVar[int]
    ENV_FIELD_NUMBER: _ClassVar[int]
    ELAPSED_FIELD_NUMBER: _ClassVar[int]
    IDENTITY_FIELD_NUMBER: _ClassVar[int]
    args: _containers.RepeatedScalarFieldContainer[str]
    input: str
    cwd: str
    env: str
    elapsed: float
    identity: _containers.ScalarMap[str, str]
    def __init__(self, args: _Optional[_Iterable[str]] = ..., input: _Optional[str] = ..., cwd: _Optional[str] = ..., env: _Optional[str] = ..., elapsed: _Optional[float] = ..., identity: _Optional[_Mapping[str, str]] = ...) -> None: ...

class HookResponse(_message.Message):
    __slots__ = ("header", "exit", "stdout", "stderr")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    EXIT_FIELD_NUMBER: _ClassVar[int]
    STDOUT_FIELD_NUMBER: _ClassVar[int]
    STDERR_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    exit: int
    stdout: str
    stderr: str
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., exit: _Optional[int] = ..., stdout: _Optional[str] = ..., stderr: _Optional[str] = ...) -> None: ...

class RegisterWorkspaceRequest(_message.Message):
    __slots__ = ("workspace", "owner", "machine", "clone_id")
    WORKSPACE_FIELD_NUMBER: _ClassVar[int]
    OWNER_FIELD_NUMBER: _ClassVar[int]
    MACHINE_FIELD_NUMBER: _ClassVar[int]
    CLONE_ID_FIELD_NUMBER: _ClassVar[int]
    workspace: WorkspaceLocator
    owner: str
    machine: str
    clone_id: str
    def __init__(self, workspace: _Optional[_Union[WorkspaceLocator, _Mapping]] = ..., owner: _Optional[str] = ..., machine: _Optional[str] = ..., clone_id: _Optional[str] = ...) -> None: ...

class ListWorkspacesRequest(_message.Message):
    __slots__ = ("kind",)
    KIND_FIELD_NUMBER: _ClassVar[int]
    kind: str
    def __init__(self, kind: _Optional[str] = ...) -> None: ...

class ListWorkspacesResponse(_message.Message):
    __slots__ = ("header", "workspaces")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    WORKSPACES_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    workspaces: _containers.RepeatedCompositeFieldContainer[_txn_pb2.Workspace]
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., workspaces: _Optional[_Iterable[_Union[_txn_pb2.Workspace, _Mapping]]] = ...) -> None: ...

class ForwardRequest(_message.Message):
    __slots__ = ("workspace_id", "events", "published")
    WORKSPACE_ID_FIELD_NUMBER: _ClassVar[int]
    EVENTS_FIELD_NUMBER: _ClassVar[int]
    PUBLISHED_FIELD_NUMBER: _ClassVar[int]
    workspace_id: str
    events: _containers.RepeatedCompositeFieldContainer[ForwardedEvent]
    published: str
    def __init__(self, workspace_id: _Optional[str] = ..., events: _Optional[_Iterable[_Union[ForwardedEvent, _Mapping]]] = ..., published: _Optional[str] = ...) -> None: ...

class ForwardedEvent(_message.Message):
    __slots__ = ("seq", "args", "input", "head", "branch", "capture", "shown", "published", "agent_label", "task", "ts")
    SEQ_FIELD_NUMBER: _ClassVar[int]
    ARGS_FIELD_NUMBER: _ClassVar[int]
    INPUT_FIELD_NUMBER: _ClassVar[int]
    HEAD_FIELD_NUMBER: _ClassVar[int]
    BRANCH_FIELD_NUMBER: _ClassVar[int]
    CAPTURE_FIELD_NUMBER: _ClassVar[int]
    SHOWN_FIELD_NUMBER: _ClassVar[int]
    PUBLISHED_FIELD_NUMBER: _ClassVar[int]
    AGENT_LABEL_FIELD_NUMBER: _ClassVar[int]
    TASK_FIELD_NUMBER: _ClassVar[int]
    TS_FIELD_NUMBER: _ClassVar[int]
    seq: int
    args: _containers.RepeatedScalarFieldContainer[str]
    input: str
    head: str
    branch: str
    capture: str
    shown: _containers.RepeatedScalarFieldContainer[int]
    published: str
    agent_label: str
    task: str
    ts: int
    def __init__(self, seq: _Optional[int] = ..., args: _Optional[_Iterable[str]] = ..., input: _Optional[str] = ..., head: _Optional[str] = ..., branch: _Optional[str] = ..., capture: _Optional[str] = ..., shown: _Optional[_Iterable[int]] = ..., published: _Optional[str] = ..., agent_label: _Optional[str] = ..., task: _Optional[str] = ..., ts: _Optional[int] = ...) -> None: ...

class ForwardResponse(_message.Message):
    __slots__ = ("header", "applied", "texts", "news")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    APPLIED_FIELD_NUMBER: _ClassVar[int]
    TEXTS_FIELD_NUMBER: _ClassVar[int]
    NEWS_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    applied: int
    texts: _containers.RepeatedCompositeFieldContainer[SessionText]
    news: NewsResponse
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., applied: _Optional[int] = ..., texts: _Optional[_Iterable[_Union[SessionText, _Mapping]]] = ..., news: _Optional[_Union[NewsResponse, _Mapping]] = ...) -> None: ...

class SessionText(_message.Message):
    __slots__ = ("session", "text")
    SESSION_FIELD_NUMBER: _ClassVar[int]
    TEXT_FIELD_NUMBER: _ClassVar[int]
    session: str
    text: str
    def __init__(self, session: _Optional[str] = ..., text: _Optional[str] = ...) -> None: ...

class NewsRequest(_message.Message):
    __slots__ = ("workspace_id",)
    WORKSPACE_ID_FIELD_NUMBER: _ClassVar[int]
    workspace_id: str
    def __init__(self, workspace_id: _Optional[str] = ...) -> None: ...

class NewsResponse(_message.Message):
    __slots__ = ("header", "sessions", "applied", "locks", "lock_rules", "sync")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    SESSIONS_FIELD_NUMBER: _ClassVar[int]
    APPLIED_FIELD_NUMBER: _ClassVar[int]
    LOCKS_FIELD_NUMBER: _ClassVar[int]
    LOCK_RULES_FIELD_NUMBER: _ClassVar[int]
    SYNC_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    sessions: _containers.RepeatedCompositeFieldContainer[SessionNews]
    applied: int
    locks: _containers.RepeatedCompositeFieldContainer[WriteLock]
    lock_rules: str
    sync: SyncDue
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., sessions: _Optional[_Iterable[_Union[SessionNews, _Mapping]]] = ..., applied: _Optional[int] = ..., locks: _Optional[_Iterable[_Union[WriteLock, _Mapping]]] = ..., lock_rules: _Optional[str] = ..., sync: _Optional[_Union[SyncDue, _Mapping]] = ...) -> None: ...

class SyncDue(_message.Message):
    __slots__ = ("txn", "target", "tip", "head")
    TXN_FIELD_NUMBER: _ClassVar[int]
    TARGET_FIELD_NUMBER: _ClassVar[int]
    TIP_FIELD_NUMBER: _ClassVar[int]
    HEAD_FIELD_NUMBER: _ClassVar[int]
    txn: int
    target: str
    tip: str
    head: str
    def __init__(self, txn: _Optional[int] = ..., target: _Optional[str] = ..., tip: _Optional[str] = ..., head: _Optional[str] = ...) -> None: ...

class WriteLock(_message.Message):
    __slots__ = ("path", "decision", "reason")
    PATH_FIELD_NUMBER: _ClassVar[int]
    DECISION_FIELD_NUMBER: _ClassVar[int]
    REASON_FIELD_NUMBER: _ClassVar[int]
    path: str
    decision: str
    reason: str
    def __init__(self, path: _Optional[str] = ..., decision: _Optional[str] = ..., reason: _Optional[str] = ...) -> None: ...

class SessionNews(_message.Message):
    __slots__ = ("session", "items", "more")
    SESSION_FIELD_NUMBER: _ClassVar[int]
    ITEMS_FIELD_NUMBER: _ClassVar[int]
    MORE_FIELD_NUMBER: _ClassVar[int]
    session: str
    items: _containers.RepeatedCompositeFieldContainer[NewsItem]
    more: int
    def __init__(self, session: _Optional[str] = ..., items: _Optional[_Iterable[_Union[NewsItem, _Mapping]]] = ..., more: _Optional[int] = ...) -> None: ...

class NewsItem(_message.Message):
    __slots__ = ("notification", "line", "severity")
    NOTIFICATION_FIELD_NUMBER: _ClassVar[int]
    LINE_FIELD_NUMBER: _ClassVar[int]
    SEVERITY_FIELD_NUMBER: _ClassVar[int]
    notification: int
    line: str
    severity: str
    def __init__(self, notification: _Optional[int] = ..., line: _Optional[str] = ..., severity: _Optional[str] = ...) -> None: ...

class PublishRequest(_message.Message):
    __slots__ = ("workspace_id", "head", "branch", "bundle", "files", "merging", "rebasing", "busy", "reflog")
    WORKSPACE_ID_FIELD_NUMBER: _ClassVar[int]
    HEAD_FIELD_NUMBER: _ClassVar[int]
    BRANCH_FIELD_NUMBER: _ClassVar[int]
    BUNDLE_FIELD_NUMBER: _ClassVar[int]
    FILES_FIELD_NUMBER: _ClassVar[int]
    MERGING_FIELD_NUMBER: _ClassVar[int]
    REBASING_FIELD_NUMBER: _ClassVar[int]
    BUSY_FIELD_NUMBER: _ClassVar[int]
    REFLOG_FIELD_NUMBER: _ClassVar[int]
    workspace_id: str
    head: str
    branch: str
    bundle: bytes
    files: _containers.RepeatedCompositeFieldContainer[PublishedFile]
    merging: _containers.RepeatedScalarFieldContainer[str]
    rebasing: bool
    busy: str
    reflog: str
    def __init__(self, workspace_id: _Optional[str] = ..., head: _Optional[str] = ..., branch: _Optional[str] = ..., bundle: _Optional[bytes] = ..., files: _Optional[_Iterable[_Union[PublishedFile, _Mapping]]] = ..., merging: _Optional[_Iterable[str]] = ..., rebasing: bool = ..., busy: _Optional[str] = ..., reflog: _Optional[str] = ...) -> None: ...

class PublishedFile(_message.Message):
    __slots__ = ("path", "content", "executable")
    PATH_FIELD_NUMBER: _ClassVar[int]
    CONTENT_FIELD_NUMBER: _ClassVar[int]
    EXECUTABLE_FIELD_NUMBER: _ClassVar[int]
    path: str
    content: bytes
    executable: bool
    def __init__(self, path: _Optional[str] = ..., content: _Optional[bytes] = ..., executable: bool = ...) -> None: ...

class PublishResponse(_message.Message):
    __slots__ = ("header", "published")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    PUBLISHED_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    published: str
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., published: _Optional[str] = ...) -> None: ...
