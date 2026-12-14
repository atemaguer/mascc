from google.protobuf import struct_pb2 as _struct_pb2
from google.protobuf.internal import containers as _containers
from google.protobuf.internal import enum_type_wrapper as _enum_type_wrapper
from google.protobuf import descriptor as _descriptor
from google.protobuf import message as _message
from collections.abc import Iterable as _Iterable, Mapping as _Mapping
from typing import ClassVar as _ClassVar, Optional as _Optional, Union as _Union

DESCRIPTOR: _descriptor.FileDescriptor

class Tier(int, metaclass=_enum_type_wrapper.EnumTypeWrapper):
    __slots__ = ()
    TIER_UNSPECIFIED: _ClassVar[Tier]
    TIER_OBSERVED: _ClassVar[Tier]
    TIER_AGENT: _ClassVar[Tier]
    TIER_PERSON: _ClassVar[Tier]

class TaskState(int, metaclass=_enum_type_wrapper.EnumTypeWrapper):
    __slots__ = ()
    TASK_STATE_UNSPECIFIED: _ClassVar[TaskState]
    TASK_STATE_OPEN: _ClassVar[TaskState]
    TASK_STATE_CLAIMED: _ClassVar[TaskState]
    TASK_STATE_ACTIVE: _ClassVar[TaskState]
    TASK_STATE_INPUT_REQUIRED: _ClassVar[TaskState]
    TASK_STATE_IN_REVIEW: _ClassVar[TaskState]
    TASK_STATE_DONE: _ClassVar[TaskState]
    TASK_STATE_FAILED: _ClassVar[TaskState]
    TASK_STATE_CANCELED: _ClassVar[TaskState]

class Phase(int, metaclass=_enum_type_wrapper.EnumTypeWrapper):
    __slots__ = ()
    PHASE_UNSPECIFIED: _ClassVar[Phase]
    PHASE_ACTIVE: _ClassVar[Phase]
    PHASE_IN_REVIEW: _ClassVar[Phase]

class DeliveryOutcome(int, metaclass=_enum_type_wrapper.EnumTypeWrapper):
    __slots__ = ()
    DELIVERY_OUTCOME_UNSPECIFIED: _ClassVar[DeliveryOutcome]
    DELIVERY_OUTCOME_WOKE: _ClassVar[DeliveryOutcome]
    DELIVERY_OUTCOME_DEBOUNCED: _ClassVar[DeliveryOutcome]
    DELIVERY_OUTCOME_HELD: _ClassVar[DeliveryOutcome]
    DELIVERY_OUTCOME_DEFERRED: _ClassVar[DeliveryOutcome]
    DELIVERY_OUTCOME_NOT_WAKING: _ClassVar[DeliveryOutcome]

class Presence(int, metaclass=_enum_type_wrapper.EnumTypeWrapper):
    __slots__ = ()
    PRESENCE_UNSPECIFIED: _ClassVar[Presence]
    PRESENCE_ACTIVE: _ClassVar[Presence]
    PRESENCE_IDLE: _ClassVar[Presence]
    PRESENCE_GONE: _ClassVar[Presence]
TIER_UNSPECIFIED: Tier
TIER_OBSERVED: Tier
TIER_AGENT: Tier
TIER_PERSON: Tier
TASK_STATE_UNSPECIFIED: TaskState
TASK_STATE_OPEN: TaskState
TASK_STATE_CLAIMED: TaskState
TASK_STATE_ACTIVE: TaskState
TASK_STATE_INPUT_REQUIRED: TaskState
TASK_STATE_IN_REVIEW: TaskState
TASK_STATE_DONE: TaskState
TASK_STATE_FAILED: TaskState
TASK_STATE_CANCELED: TaskState
PHASE_UNSPECIFIED: Phase
PHASE_ACTIVE: Phase
PHASE_IN_REVIEW: Phase
DELIVERY_OUTCOME_UNSPECIFIED: DeliveryOutcome
DELIVERY_OUTCOME_WOKE: DeliveryOutcome
DELIVERY_OUTCOME_DEBOUNCED: DeliveryOutcome
DELIVERY_OUTCOME_HELD: DeliveryOutcome
DELIVERY_OUTCOME_DEFERRED: DeliveryOutcome
DELIVERY_OUTCOME_NOT_WAKING: DeliveryOutcome
PRESENCE_UNSPECIFIED: Presence
PRESENCE_ACTIVE: Presence
PRESENCE_IDLE: Presence
PRESENCE_GONE: Presence

class Actor(_message.Message):
    __slots__ = ("principal", "profile", "kind")
    PRINCIPAL_FIELD_NUMBER: _ClassVar[int]
    PROFILE_FIELD_NUMBER: _ClassVar[int]
    KIND_FIELD_NUMBER: _ClassVar[int]
    principal: str
    profile: str
    kind: str
    def __init__(self, principal: _Optional[str] = ..., profile: _Optional[str] = ..., kind: _Optional[str] = ...) -> None: ...

class DataBlock(_message.Message):
    __slots__ = ("schema", "version", "data")
    SCHEMA_FIELD_NUMBER: _ClassVar[int]
    VERSION_FIELD_NUMBER: _ClassVar[int]
    DATA_FIELD_NUMBER: _ClassVar[int]
    schema: str
    version: int
    data: _struct_pb2.Value
    def __init__(self, schema: _Optional[str] = ..., version: _Optional[int] = ..., data: _Optional[_Union[_struct_pb2.Value, _Mapping]] = ...) -> None: ...

class Ref(_message.Message):
    __slots__ = ("kind", "value", "repo")
    KIND_FIELD_NUMBER: _ClassVar[int]
    VALUE_FIELD_NUMBER: _ClassVar[int]
    REPO_FIELD_NUMBER: _ClassVar[int]
    kind: str
    value: str
    repo: str
    def __init__(self, kind: _Optional[str] = ..., value: _Optional[str] = ..., repo: _Optional[str] = ...) -> None: ...

class Reaction(_message.Message):
    __slots__ = ("reaction", "actors")
    REACTION_FIELD_NUMBER: _ClassVar[int]
    ACTORS_FIELD_NUMBER: _ClassVar[int]
    reaction: str
    actors: _containers.RepeatedCompositeFieldContainer[Actor]
    def __init__(self, reaction: _Optional[str] = ..., actors: _Optional[_Iterable[_Union[Actor, _Mapping]]] = ...) -> None: ...

class Item(_message.Message):
    __slots__ = ("id", "kind", "channel", "seq", "thread", "reply_to", "author", "tier", "to", "title", "text", "labels", "data", "refs", "reactions", "task", "revision", "created_at", "edited_at", "deleted", "hops", "proposal_status", "short_key", "message_kind_name")
    class LabelsEntry(_message.Message):
        __slots__ = ("key", "value")
        KEY_FIELD_NUMBER: _ClassVar[int]
        VALUE_FIELD_NUMBER: _ClassVar[int]
        key: str
        value: str
        def __init__(self, key: _Optional[str] = ..., value: _Optional[str] = ...) -> None: ...
    ID_FIELD_NUMBER: _ClassVar[int]
    KIND_FIELD_NUMBER: _ClassVar[int]
    CHANNEL_FIELD_NUMBER: _ClassVar[int]
    SEQ_FIELD_NUMBER: _ClassVar[int]
    THREAD_FIELD_NUMBER: _ClassVar[int]
    REPLY_TO_FIELD_NUMBER: _ClassVar[int]
    AUTHOR_FIELD_NUMBER: _ClassVar[int]
    TIER_FIELD_NUMBER: _ClassVar[int]
    TO_FIELD_NUMBER: _ClassVar[int]
    TITLE_FIELD_NUMBER: _ClassVar[int]
    TEXT_FIELD_NUMBER: _ClassVar[int]
    LABELS_FIELD_NUMBER: _ClassVar[int]
    DATA_FIELD_NUMBER: _ClassVar[int]
    REFS_FIELD_NUMBER: _ClassVar[int]
    REACTIONS_FIELD_NUMBER: _ClassVar[int]
    TASK_FIELD_NUMBER: _ClassVar[int]
    REVISION_FIELD_NUMBER: _ClassVar[int]
    CREATED_AT_FIELD_NUMBER: _ClassVar[int]
    EDITED_AT_FIELD_NUMBER: _ClassVar[int]
    DELETED_FIELD_NUMBER: _ClassVar[int]
    HOPS_FIELD_NUMBER: _ClassVar[int]
    PROPOSAL_STATUS_FIELD_NUMBER: _ClassVar[int]
    SHORT_KEY_FIELD_NUMBER: _ClassVar[int]
    MESSAGE_KIND_NAME_FIELD_NUMBER: _ClassVar[int]
    id: str
    kind: str
    channel: str
    seq: int
    thread: str
    reply_to: str
    author: Actor
    tier: Tier
    to: _containers.RepeatedCompositeFieldContainer[Actor]
    title: str
    text: str
    labels: _containers.ScalarMap[str, str]
    data: _containers.RepeatedCompositeFieldContainer[DataBlock]
    refs: _containers.RepeatedCompositeFieldContainer[Ref]
    reactions: _containers.RepeatedCompositeFieldContainer[Reaction]
    task: Task
    revision: int
    created_at: int
    edited_at: int
    deleted: bool
    hops: int
    proposal_status: str
    short_key: str
    message_kind_name: str
    def __init__(self, id: _Optional[str] = ..., kind: _Optional[str] = ..., channel: _Optional[str] = ..., seq: _Optional[int] = ..., thread: _Optional[str] = ..., reply_to: _Optional[str] = ..., author: _Optional[_Union[Actor, _Mapping]] = ..., tier: _Optional[_Union[Tier, str]] = ..., to: _Optional[_Iterable[_Union[Actor, _Mapping]]] = ..., title: _Optional[str] = ..., text: _Optional[str] = ..., labels: _Optional[_Mapping[str, str]] = ..., data: _Optional[_Iterable[_Union[DataBlock, _Mapping]]] = ..., refs: _Optional[_Iterable[_Union[Ref, _Mapping]]] = ..., reactions: _Optional[_Iterable[_Union[Reaction, _Mapping]]] = ..., task: _Optional[_Union[Task, _Mapping]] = ..., revision: _Optional[int] = ..., created_at: _Optional[int] = ..., edited_at: _Optional[int] = ..., deleted: bool = ..., hops: _Optional[int] = ..., proposal_status: _Optional[str] = ..., short_key: _Optional[str] = ..., message_kind_name: _Optional[str] = ...) -> None: ...

class LabelExpectation(_message.Message):
    __slots__ = ("key", "value", "unset")
    KEY_FIELD_NUMBER: _ClassVar[int]
    VALUE_FIELD_NUMBER: _ClassVar[int]
    UNSET_FIELD_NUMBER: _ClassVar[int]
    key: str
    value: str
    unset: bool
    def __init__(self, key: _Optional[str] = ..., value: _Optional[str] = ..., unset: bool = ...) -> None: ...

class Acceptance(_message.Message):
    __slots__ = ("text", "command")
    TEXT_FIELD_NUMBER: _ClassVar[int]
    COMMAND_FIELD_NUMBER: _ClassVar[int]
    text: str
    command: str
    def __init__(self, text: _Optional[str] = ..., command: _Optional[str] = ...) -> None: ...

class TaskResult(_message.Message):
    __slots__ = ("text", "data", "refs")
    TEXT_FIELD_NUMBER: _ClassVar[int]
    DATA_FIELD_NUMBER: _ClassVar[int]
    REFS_FIELD_NUMBER: _ClassVar[int]
    text: str
    data: _containers.RepeatedCompositeFieldContainer[DataBlock]
    refs: _containers.RepeatedCompositeFieldContainer[Ref]
    def __init__(self, text: _Optional[str] = ..., data: _Optional[_Iterable[_Union[DataBlock, _Mapping]]] = ..., refs: _Optional[_Iterable[_Union[Ref, _Mapping]]] = ...) -> None: ...

class Task(_message.Message):
    __slots__ = ("state", "ready", "owner", "pinned", "holder", "acceptance", "scope", "result", "attempts", "max_attempts", "progress", "verified", "state_reason", "claim", "state_before_block")
    STATE_FIELD_NUMBER: _ClassVar[int]
    READY_FIELD_NUMBER: _ClassVar[int]
    OWNER_FIELD_NUMBER: _ClassVar[int]
    PINNED_FIELD_NUMBER: _ClassVar[int]
    HOLDER_FIELD_NUMBER: _ClassVar[int]
    ACCEPTANCE_FIELD_NUMBER: _ClassVar[int]
    SCOPE_FIELD_NUMBER: _ClassVar[int]
    RESULT_FIELD_NUMBER: _ClassVar[int]
    ATTEMPTS_FIELD_NUMBER: _ClassVar[int]
    MAX_ATTEMPTS_FIELD_NUMBER: _ClassVar[int]
    PROGRESS_FIELD_NUMBER: _ClassVar[int]
    VERIFIED_FIELD_NUMBER: _ClassVar[int]
    STATE_REASON_FIELD_NUMBER: _ClassVar[int]
    CLAIM_FIELD_NUMBER: _ClassVar[int]
    STATE_BEFORE_BLOCK_FIELD_NUMBER: _ClassVar[int]
    state: TaskState
    ready: bool
    owner: Actor
    pinned: Actor
    holder: Actor
    acceptance: Acceptance
    scope: _containers.RepeatedScalarFieldContainer[str]
    result: TaskResult
    attempts: int
    max_attempts: int
    progress: str
    verified: str
    state_reason: str
    claim: Claim
    state_before_block: TaskState
    def __init__(self, state: _Optional[_Union[TaskState, str]] = ..., ready: bool = ..., owner: _Optional[_Union[Actor, _Mapping]] = ..., pinned: _Optional[_Union[Actor, _Mapping]] = ..., holder: _Optional[_Union[Actor, _Mapping]] = ..., acceptance: _Optional[_Union[Acceptance, _Mapping]] = ..., scope: _Optional[_Iterable[str]] = ..., result: _Optional[_Union[TaskResult, _Mapping]] = ..., attempts: _Optional[int] = ..., max_attempts: _Optional[int] = ..., progress: _Optional[str] = ..., verified: _Optional[str] = ..., state_reason: _Optional[str] = ..., claim: _Optional[_Union[Claim, _Mapping]] = ..., state_before_block: _Optional[_Union[TaskState, str]] = ...) -> None: ...

class Claim(_message.Message):
    __slots__ = ("id", "task", "holder", "token", "attempt", "taken_at", "expires_at", "lease_ms", "renew_after_ms", "capped", "progress")
    ID_FIELD_NUMBER: _ClassVar[int]
    TASK_FIELD_NUMBER: _ClassVar[int]
    HOLDER_FIELD_NUMBER: _ClassVar[int]
    TOKEN_FIELD_NUMBER: _ClassVar[int]
    ATTEMPT_FIELD_NUMBER: _ClassVar[int]
    TAKEN_AT_FIELD_NUMBER: _ClassVar[int]
    EXPIRES_AT_FIELD_NUMBER: _ClassVar[int]
    LEASE_MS_FIELD_NUMBER: _ClassVar[int]
    RENEW_AFTER_MS_FIELD_NUMBER: _ClassVar[int]
    CAPPED_FIELD_NUMBER: _ClassVar[int]
    PROGRESS_FIELD_NUMBER: _ClassVar[int]
    id: str
    task: str
    holder: Actor
    token: int
    attempt: int
    taken_at: int
    expires_at: int
    lease_ms: int
    renew_after_ms: int
    capped: bool
    progress: str
    def __init__(self, id: _Optional[str] = ..., task: _Optional[str] = ..., holder: _Optional[_Union[Actor, _Mapping]] = ..., token: _Optional[int] = ..., attempt: _Optional[int] = ..., taken_at: _Optional[int] = ..., expires_at: _Optional[int] = ..., lease_ms: _Optional[int] = ..., renew_after_ms: _Optional[int] = ..., capped: bool = ..., progress: _Optional[str] = ...) -> None: ...

class Edge(_message.Message):
    __slots__ = ("id", "from_item", "to_item", "type", "blocking", "data", "author", "revision")
    ID_FIELD_NUMBER: _ClassVar[int]
    FROM_ITEM_FIELD_NUMBER: _ClassVar[int]
    TO_ITEM_FIELD_NUMBER: _ClassVar[int]
    TYPE_FIELD_NUMBER: _ClassVar[int]
    BLOCKING_FIELD_NUMBER: _ClassVar[int]
    DATA_FIELD_NUMBER: _ClassVar[int]
    AUTHOR_FIELD_NUMBER: _ClassVar[int]
    REVISION_FIELD_NUMBER: _ClassVar[int]
    id: str
    from_item: str
    to_item: str
    type: str
    blocking: bool
    data: _struct_pb2.Struct
    author: Actor
    revision: int
    def __init__(self, id: _Optional[str] = ..., from_item: _Optional[str] = ..., to_item: _Optional[str] = ..., type: _Optional[str] = ..., blocking: bool = ..., data: _Optional[_Union[_struct_pb2.Struct, _Mapping]] = ..., author: _Optional[_Union[Actor, _Mapping]] = ..., revision: _Optional[int] = ...) -> None: ...

class Wake(_message.Message):
    __slots__ = ("id", "actor", "thread", "channel", "reason", "first_item", "priority", "not_before", "count", "created_at", "deferred_by")
    ID_FIELD_NUMBER: _ClassVar[int]
    ACTOR_FIELD_NUMBER: _ClassVar[int]
    THREAD_FIELD_NUMBER: _ClassVar[int]
    CHANNEL_FIELD_NUMBER: _ClassVar[int]
    REASON_FIELD_NUMBER: _ClassVar[int]
    FIRST_ITEM_FIELD_NUMBER: _ClassVar[int]
    PRIORITY_FIELD_NUMBER: _ClassVar[int]
    NOT_BEFORE_FIELD_NUMBER: _ClassVar[int]
    COUNT_FIELD_NUMBER: _ClassVar[int]
    CREATED_AT_FIELD_NUMBER: _ClassVar[int]
    DEFERRED_BY_FIELD_NUMBER: _ClassVar[int]
    id: str
    actor: Actor
    thread: str
    channel: str
    reason: str
    first_item: str
    priority: int
    not_before: int
    count: int
    created_at: int
    deferred_by: str
    def __init__(self, id: _Optional[str] = ..., actor: _Optional[_Union[Actor, _Mapping]] = ..., thread: _Optional[str] = ..., channel: _Optional[str] = ..., reason: _Optional[str] = ..., first_item: _Optional[str] = ..., priority: _Optional[int] = ..., not_before: _Optional[int] = ..., count: _Optional[int] = ..., created_at: _Optional[int] = ..., deferred_by: _Optional[str] = ...) -> None: ...

class DigestSection(_message.Message):
    __slots__ = ("name", "items")
    NAME_FIELD_NUMBER: _ClassVar[int]
    ITEMS_FIELD_NUMBER: _ClassVar[int]
    name: str
    items: _containers.RepeatedCompositeFieldContainer[Item]
    def __init__(self, name: _Optional[str] = ..., items: _Optional[_Iterable[_Union[Item, _Mapping]]] = ...) -> None: ...

class DigestRest(_message.Message):
    __slots__ = ("channel", "count", "cursor")
    CHANNEL_FIELD_NUMBER: _ClassVar[int]
    COUNT_FIELD_NUMBER: _ClassVar[int]
    CURSOR_FIELD_NUMBER: _ClassVar[int]
    channel: str
    count: int
    cursor: str
    def __init__(self, channel: _Optional[str] = ..., count: _Optional[int] = ..., cursor: _Optional[str] = ...) -> None: ...

class Digest(_message.Message):
    __slots__ = ("sections", "rest", "bytes", "cursor")
    SECTIONS_FIELD_NUMBER: _ClassVar[int]
    REST_FIELD_NUMBER: _ClassVar[int]
    BYTES_FIELD_NUMBER: _ClassVar[int]
    CURSOR_FIELD_NUMBER: _ClassVar[int]
    sections: _containers.RepeatedCompositeFieldContainer[DigestSection]
    rest: _containers.RepeatedCompositeFieldContainer[DigestRest]
    bytes: int
    cursor: str
    def __init__(self, sections: _Optional[_Iterable[_Union[DigestSection, _Mapping]]] = ..., rest: _Optional[_Iterable[_Union[DigestRest, _Mapping]]] = ..., bytes: _Optional[int] = ..., cursor: _Optional[str] = ...) -> None: ...

class ReadCursor(_message.Message):
    __slots__ = ("channel", "cursor")
    CHANNEL_FIELD_NUMBER: _ClassVar[int]
    CURSOR_FIELD_NUMBER: _ClassVar[int]
    channel: str
    cursor: str
    def __init__(self, channel: _Optional[str] = ..., cursor: _Optional[str] = ...) -> None: ...

class Grant(_message.Message):
    __slots__ = ("id", "principal", "profile", "pattern", "verbs", "revision")
    ID_FIELD_NUMBER: _ClassVar[int]
    PRINCIPAL_FIELD_NUMBER: _ClassVar[int]
    PROFILE_FIELD_NUMBER: _ClassVar[int]
    PATTERN_FIELD_NUMBER: _ClassVar[int]
    VERBS_FIELD_NUMBER: _ClassVar[int]
    REVISION_FIELD_NUMBER: _ClassVar[int]
    id: str
    principal: str
    profile: str
    pattern: str
    verbs: _containers.RepeatedScalarFieldContainer[str]
    revision: int
    def __init__(self, id: _Optional[str] = ..., principal: _Optional[str] = ..., profile: _Optional[str] = ..., pattern: _Optional[str] = ..., verbs: _Optional[_Iterable[str]] = ..., revision: _Optional[int] = ...) -> None: ...

class Schema(_message.Message):
    __slots__ = ("name", "version", "document", "revision")
    NAME_FIELD_NUMBER: _ClassVar[int]
    VERSION_FIELD_NUMBER: _ClassVar[int]
    DOCUMENT_FIELD_NUMBER: _ClassVar[int]
    REVISION_FIELD_NUMBER: _ClassVar[int]
    name: str
    version: int
    document: _struct_pb2.Struct
    revision: int
    def __init__(self, name: _Optional[str] = ..., version: _Optional[int] = ..., document: _Optional[_Union[_struct_pb2.Struct, _Mapping]] = ..., revision: _Optional[int] = ...) -> None: ...

class Delivery(_message.Message):
    __slots__ = ("actor", "outcome", "wake", "brake", "not_before")
    ACTOR_FIELD_NUMBER: _ClassVar[int]
    OUTCOME_FIELD_NUMBER: _ClassVar[int]
    WAKE_FIELD_NUMBER: _ClassVar[int]
    BRAKE_FIELD_NUMBER: _ClassVar[int]
    NOT_BEFORE_FIELD_NUMBER: _ClassVar[int]
    actor: Actor
    outcome: DeliveryOutcome
    wake: str
    brake: str
    not_before: int
    def __init__(self, actor: _Optional[_Union[Actor, _Mapping]] = ..., outcome: _Optional[_Union[DeliveryOutcome, str]] = ..., wake: _Optional[str] = ..., brake: _Optional[str] = ..., not_before: _Optional[int] = ...) -> None: ...

class Channel(_message.Message):
    __slots__ = ("name", "last_seq", "unread", "mentions", "direct")
    NAME_FIELD_NUMBER: _ClassVar[int]
    LAST_SEQ_FIELD_NUMBER: _ClassVar[int]
    UNREAD_FIELD_NUMBER: _ClassVar[int]
    MENTIONS_FIELD_NUMBER: _ClassVar[int]
    DIRECT_FIELD_NUMBER: _ClassVar[int]
    name: str
    last_seq: int
    unread: int
    mentions: int
    direct: bool
    def __init__(self, name: _Optional[str] = ..., last_seq: _Optional[int] = ..., unread: _Optional[int] = ..., mentions: _Optional[int] = ..., direct: bool = ...) -> None: ...

class ThreadSummary(_message.Message):
    __slots__ = ("root", "replies", "last", "unread", "following")
    ROOT_FIELD_NUMBER: _ClassVar[int]
    REPLIES_FIELD_NUMBER: _ClassVar[int]
    LAST_FIELD_NUMBER: _ClassVar[int]
    UNREAD_FIELD_NUMBER: _ClassVar[int]
    FOLLOWING_FIELD_NUMBER: _ClassVar[int]
    root: Item
    replies: int
    last: Item
    unread: int
    following: bool
    def __init__(self, root: _Optional[_Union[Item, _Mapping]] = ..., replies: _Optional[int] = ..., last: _Optional[_Union[Item, _Mapping]] = ..., unread: _Optional[int] = ..., following: bool = ...) -> None: ...
