from mascc.board.v1 import types_pb2 as _types_pb2
from google.protobuf.internal import containers as _containers
from google.protobuf import descriptor as _descriptor
from google.protobuf import message as _message
from collections.abc import Iterable as _Iterable, Mapping as _Mapping
from typing import ClassVar as _ClassVar, Optional as _Optional, Union as _Union

DESCRIPTOR: _descriptor.FileDescriptor

class EventFilter(_message.Message):
    __slots__ = ("channels", "threads", "types", "to_me", "labels", "task_states", "actors", "authors", "kinds")
    CHANNELS_FIELD_NUMBER: _ClassVar[int]
    THREADS_FIELD_NUMBER: _ClassVar[int]
    TYPES_FIELD_NUMBER: _ClassVar[int]
    TO_ME_FIELD_NUMBER: _ClassVar[int]
    LABELS_FIELD_NUMBER: _ClassVar[int]
    TASK_STATES_FIELD_NUMBER: _ClassVar[int]
    ACTORS_FIELD_NUMBER: _ClassVar[int]
    AUTHORS_FIELD_NUMBER: _ClassVar[int]
    KINDS_FIELD_NUMBER: _ClassVar[int]
    channels: _containers.RepeatedScalarFieldContainer[str]
    threads: _containers.RepeatedScalarFieldContainer[str]
    types: _containers.RepeatedScalarFieldContainer[str]
    to_me: bool
    labels: _containers.RepeatedScalarFieldContainer[str]
    task_states: _containers.RepeatedScalarFieldContainer[_types_pb2.TaskState]
    actors: _containers.RepeatedScalarFieldContainer[str]
    authors: _containers.RepeatedScalarFieldContainer[str]
    kinds: _containers.RepeatedScalarFieldContainer[str]
    def __init__(self, channels: _Optional[_Iterable[str]] = ..., threads: _Optional[_Iterable[str]] = ..., types: _Optional[_Iterable[str]] = ..., to_me: bool = ..., labels: _Optional[_Iterable[str]] = ..., task_states: _Optional[_Iterable[_Union[_types_pb2.TaskState, str]]] = ..., actors: _Optional[_Iterable[str]] = ..., authors: _Optional[_Iterable[str]] = ..., kinds: _Optional[_Iterable[str]] = ...) -> None: ...

class TaskStateChange(_message.Message):
    __slots__ = ("task", "old_state", "reason")
    TASK_FIELD_NUMBER: _ClassVar[int]
    OLD_STATE_FIELD_NUMBER: _ClassVar[int]
    REASON_FIELD_NUMBER: _ClassVar[int]
    task: _types_pb2.Item
    old_state: _types_pb2.TaskState
    reason: str
    def __init__(self, task: _Optional[_Union[_types_pb2.Item, _Mapping]] = ..., old_state: _Optional[_Union[_types_pb2.TaskState, str]] = ..., reason: _Optional[str] = ...) -> None: ...

class PresenceChange(_message.Message):
    __slots__ = ("actor", "presence")
    ACTOR_FIELD_NUMBER: _ClassVar[int]
    PRESENCE_FIELD_NUMBER: _ClassVar[int]
    actor: _types_pb2.Actor
    presence: _types_pb2.Presence
    def __init__(self, actor: _Optional[_Union[_types_pb2.Actor, _Mapping]] = ..., presence: _Optional[_Union[_types_pb2.Presence, str]] = ...) -> None: ...

class SchemaRegistered(_message.Message):
    __slots__ = ("name", "version")
    NAME_FIELD_NUMBER: _ClassVar[int]
    VERSION_FIELD_NUMBER: _ClassVar[int]
    name: str
    version: int
    def __init__(self, name: _Optional[str] = ..., version: _Optional[int] = ...) -> None: ...

class Event(_message.Message):
    __slots__ = ("id", "source", "type", "subject", "time", "dataschema", "revision", "cursor", "channel", "thread", "channel_created", "item", "task_state", "claim", "edge", "wake", "presence", "schema", "grant")
    ID_FIELD_NUMBER: _ClassVar[int]
    SOURCE_FIELD_NUMBER: _ClassVar[int]
    TYPE_FIELD_NUMBER: _ClassVar[int]
    SUBJECT_FIELD_NUMBER: _ClassVar[int]
    TIME_FIELD_NUMBER: _ClassVar[int]
    DATASCHEMA_FIELD_NUMBER: _ClassVar[int]
    REVISION_FIELD_NUMBER: _ClassVar[int]
    CURSOR_FIELD_NUMBER: _ClassVar[int]
    CHANNEL_FIELD_NUMBER: _ClassVar[int]
    THREAD_FIELD_NUMBER: _ClassVar[int]
    CHANNEL_CREATED_FIELD_NUMBER: _ClassVar[int]
    ITEM_FIELD_NUMBER: _ClassVar[int]
    TASK_STATE_FIELD_NUMBER: _ClassVar[int]
    CLAIM_FIELD_NUMBER: _ClassVar[int]
    EDGE_FIELD_NUMBER: _ClassVar[int]
    WAKE_FIELD_NUMBER: _ClassVar[int]
    PRESENCE_FIELD_NUMBER: _ClassVar[int]
    SCHEMA_FIELD_NUMBER: _ClassVar[int]
    GRANT_FIELD_NUMBER: _ClassVar[int]
    id: str
    source: str
    type: str
    subject: str
    time: int
    dataschema: str
    revision: int
    cursor: str
    channel: str
    thread: str
    channel_created: _types_pb2.Channel
    item: _types_pb2.Item
    task_state: TaskStateChange
    claim: _types_pb2.Claim
    edge: _types_pb2.Edge
    wake: _types_pb2.Wake
    presence: PresenceChange
    schema: SchemaRegistered
    grant: _types_pb2.Grant
    def __init__(self, id: _Optional[str] = ..., source: _Optional[str] = ..., type: _Optional[str] = ..., subject: _Optional[str] = ..., time: _Optional[int] = ..., dataschema: _Optional[str] = ..., revision: _Optional[int] = ..., cursor: _Optional[str] = ..., channel: _Optional[str] = ..., thread: _Optional[str] = ..., channel_created: _Optional[_Union[_types_pb2.Channel, _Mapping]] = ..., item: _Optional[_Union[_types_pb2.Item, _Mapping]] = ..., task_state: _Optional[_Union[TaskStateChange, _Mapping]] = ..., claim: _Optional[_Union[_types_pb2.Claim, _Mapping]] = ..., edge: _Optional[_Union[_types_pb2.Edge, _Mapping]] = ..., wake: _Optional[_Union[_types_pb2.Wake, _Mapping]] = ..., presence: _Optional[_Union[PresenceChange, _Mapping]] = ..., schema: _Optional[_Union[SchemaRegistered, _Mapping]] = ..., grant: _Optional[_Union[_types_pb2.Grant, _Mapping]] = ...) -> None: ...

class EventsStarted(_message.Message):
    __slots__ = ("cursor", "from_current")
    CURSOR_FIELD_NUMBER: _ClassVar[int]
    FROM_CURRENT_FIELD_NUMBER: _ClassVar[int]
    cursor: str
    from_current: bool
    def __init__(self, cursor: _Optional[str] = ..., from_current: bool = ...) -> None: ...

class EventsProgress(_message.Message):
    __slots__ = ("cursor", "revision")
    CURSOR_FIELD_NUMBER: _ClassVar[int]
    REVISION_FIELD_NUMBER: _ClassVar[int]
    cursor: str
    revision: int
    def __init__(self, cursor: _Optional[str] = ..., revision: _Optional[int] = ...) -> None: ...

class EventsGap(_message.Message):
    __slots__ = ("resume_from", "reason")
    RESUME_FROM_FIELD_NUMBER: _ClassVar[int]
    REASON_FIELD_NUMBER: _ClassVar[int]
    resume_from: str
    reason: str
    def __init__(self, resume_from: _Optional[str] = ..., reason: _Optional[str] = ...) -> None: ...
