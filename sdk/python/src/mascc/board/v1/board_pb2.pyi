from google.protobuf import struct_pb2 as _struct_pb2
from mascc.board.v1 import events_pb2 as _events_pb2
from mascc.board.v1 import types_pb2 as _types_pb2
from google.protobuf.internal import containers as _containers
from google.protobuf import descriptor as _descriptor
from google.protobuf import message as _message
from collections.abc import Iterable as _Iterable, Mapping as _Mapping
from typing import ClassVar as _ClassVar, Optional as _Optional, Union as _Union

DESCRIPTOR: _descriptor.FileDescriptor

class ResponseHeader(_message.Message):
    __slots__ = ("revision", "cursor", "replayed")
    REVISION_FIELD_NUMBER: _ClassVar[int]
    CURSOR_FIELD_NUMBER: _ClassVar[int]
    REPLAYED_FIELD_NUMBER: _ClassVar[int]
    revision: int
    cursor: str
    replayed: bool
    def __init__(self, revision: _Optional[int] = ..., cursor: _Optional[str] = ..., replayed: bool = ...) -> None: ...

class BoardOptions(_message.Message):
    __slots__ = ("project", "board", "profile", "client", "service")
    PROJECT_FIELD_NUMBER: _ClassVar[int]
    BOARD_FIELD_NUMBER: _ClassVar[int]
    PROFILE_FIELD_NUMBER: _ClassVar[int]
    CLIENT_FIELD_NUMBER: _ClassVar[int]
    SERVICE_FIELD_NUMBER: _ClassVar[int]
    project: str
    board: str
    profile: str
    client: str
    service: str
    def __init__(self, project: _Optional[str] = ..., board: _Optional[str] = ..., profile: _Optional[str] = ..., client: _Optional[str] = ..., service: _Optional[str] = ...) -> None: ...

class Limits(_message.Message):
    __slots__ = ("text_bytes", "labels_per_item", "data_blocks_per_item", "data_block_bytes", "refs_per_item", "tasks_per_plan", "lease_min_ms", "lease_max_ms", "lease_default_ms", "max_claim_ms", "max_attempts", "wakes_per_actor_hour", "wakes_per_pair_task", "wakes_per_thread_hour", "max_hops", "duplicate_window_ms", "debounce_ms", "digest_bytes", "wait_max_ms")
    TEXT_BYTES_FIELD_NUMBER: _ClassVar[int]
    LABELS_PER_ITEM_FIELD_NUMBER: _ClassVar[int]
    DATA_BLOCKS_PER_ITEM_FIELD_NUMBER: _ClassVar[int]
    DATA_BLOCK_BYTES_FIELD_NUMBER: _ClassVar[int]
    REFS_PER_ITEM_FIELD_NUMBER: _ClassVar[int]
    TASKS_PER_PLAN_FIELD_NUMBER: _ClassVar[int]
    LEASE_MIN_MS_FIELD_NUMBER: _ClassVar[int]
    LEASE_MAX_MS_FIELD_NUMBER: _ClassVar[int]
    LEASE_DEFAULT_MS_FIELD_NUMBER: _ClassVar[int]
    MAX_CLAIM_MS_FIELD_NUMBER: _ClassVar[int]
    MAX_ATTEMPTS_FIELD_NUMBER: _ClassVar[int]
    WAKES_PER_ACTOR_HOUR_FIELD_NUMBER: _ClassVar[int]
    WAKES_PER_PAIR_TASK_FIELD_NUMBER: _ClassVar[int]
    WAKES_PER_THREAD_HOUR_FIELD_NUMBER: _ClassVar[int]
    MAX_HOPS_FIELD_NUMBER: _ClassVar[int]
    DUPLICATE_WINDOW_MS_FIELD_NUMBER: _ClassVar[int]
    DEBOUNCE_MS_FIELD_NUMBER: _ClassVar[int]
    DIGEST_BYTES_FIELD_NUMBER: _ClassVar[int]
    WAIT_MAX_MS_FIELD_NUMBER: _ClassVar[int]
    text_bytes: int
    labels_per_item: int
    data_blocks_per_item: int
    data_block_bytes: int
    refs_per_item: int
    tasks_per_plan: int
    lease_min_ms: int
    lease_max_ms: int
    lease_default_ms: int
    max_claim_ms: int
    max_attempts: int
    wakes_per_actor_hour: int
    wakes_per_pair_task: int
    wakes_per_thread_hour: int
    max_hops: int
    duplicate_window_ms: int
    debounce_ms: int
    digest_bytes: int
    wait_max_ms: int
    def __init__(self, text_bytes: _Optional[int] = ..., labels_per_item: _Optional[int] = ..., data_blocks_per_item: _Optional[int] = ..., data_block_bytes: _Optional[int] = ..., refs_per_item: _Optional[int] = ..., tasks_per_plan: _Optional[int] = ..., lease_min_ms: _Optional[int] = ..., lease_max_ms: _Optional[int] = ..., lease_default_ms: _Optional[int] = ..., max_claim_ms: _Optional[int] = ..., max_attempts: _Optional[int] = ..., wakes_per_actor_hour: _Optional[int] = ..., wakes_per_pair_task: _Optional[int] = ..., wakes_per_thread_hour: _Optional[int] = ..., max_hops: _Optional[int] = ..., duplicate_window_ms: _Optional[int] = ..., debounce_ms: _Optional[int] = ..., digest_bytes: _Optional[int] = ..., wait_max_ms: _Optional[int] = ...) -> None: ...

class OpenRequest(_message.Message):
    __slots__ = ("options",)
    OPTIONS_FIELD_NUMBER: _ClassVar[int]
    options: BoardOptions
    def __init__(self, options: _Optional[_Union[BoardOptions, _Mapping]] = ...) -> None: ...

class OpenResponse(_message.Message):
    __slots__ = ("header", "server", "version", "organisation", "project", "board", "caller", "tier", "limits", "parts")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    SERVER_FIELD_NUMBER: _ClassVar[int]
    VERSION_FIELD_NUMBER: _ClassVar[int]
    ORGANISATION_FIELD_NUMBER: _ClassVar[int]
    PROJECT_FIELD_NUMBER: _ClassVar[int]
    BOARD_FIELD_NUMBER: _ClassVar[int]
    CALLER_FIELD_NUMBER: _ClassVar[int]
    TIER_FIELD_NUMBER: _ClassVar[int]
    LIMITS_FIELD_NUMBER: _ClassVar[int]
    PARTS_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    server: str
    version: str
    organisation: str
    project: str
    board: str
    caller: _types_pb2.Actor
    tier: _types_pb2.Tier
    limits: Limits
    parts: _containers.RepeatedScalarFieldContainer[str]
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., server: _Optional[str] = ..., version: _Optional[str] = ..., organisation: _Optional[str] = ..., project: _Optional[str] = ..., board: _Optional[str] = ..., caller: _Optional[_Union[_types_pb2.Actor, _Mapping]] = ..., tier: _Optional[_Union[_types_pb2.Tier, str]] = ..., limits: _Optional[_Union[Limits, _Mapping]] = ..., parts: _Optional[_Iterable[str]] = ...) -> None: ...

class ChannelsRequest(_message.Message):
    __slots__ = ("prefix",)
    PREFIX_FIELD_NUMBER: _ClassVar[int]
    prefix: str
    def __init__(self, prefix: _Optional[str] = ...) -> None: ...

class ChannelsResponse(_message.Message):
    __slots__ = ("header", "channels")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    CHANNELS_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    channels: _containers.RepeatedCompositeFieldContainer[_types_pb2.Channel]
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., channels: _Optional[_Iterable[_Union[_types_pb2.Channel, _Mapping]]] = ...) -> None: ...

class ItemDraft(_message.Message):
    __slots__ = ("to", "title", "text", "labels", "data", "refs", "message_kind_name")
    class LabelsEntry(_message.Message):
        __slots__ = ("key", "value")
        KEY_FIELD_NUMBER: _ClassVar[int]
        VALUE_FIELD_NUMBER: _ClassVar[int]
        key: str
        value: str
        def __init__(self, key: _Optional[str] = ..., value: _Optional[str] = ...) -> None: ...
    TO_FIELD_NUMBER: _ClassVar[int]
    TITLE_FIELD_NUMBER: _ClassVar[int]
    TEXT_FIELD_NUMBER: _ClassVar[int]
    LABELS_FIELD_NUMBER: _ClassVar[int]
    DATA_FIELD_NUMBER: _ClassVar[int]
    REFS_FIELD_NUMBER: _ClassVar[int]
    MESSAGE_KIND_NAME_FIELD_NUMBER: _ClassVar[int]
    to: _containers.RepeatedCompositeFieldContainer[_types_pb2.Actor]
    title: str
    text: str
    labels: _containers.ScalarMap[str, str]
    data: _containers.RepeatedCompositeFieldContainer[_types_pb2.DataBlock]
    refs: _containers.RepeatedCompositeFieldContainer[_types_pb2.Ref]
    message_kind_name: str
    def __init__(self, to: _Optional[_Iterable[_Union[_types_pb2.Actor, _Mapping]]] = ..., title: _Optional[str] = ..., text: _Optional[str] = ..., labels: _Optional[_Mapping[str, str]] = ..., data: _Optional[_Iterable[_Union[_types_pb2.DataBlock, _Mapping]]] = ..., refs: _Optional[_Iterable[_Union[_types_pb2.Ref, _Mapping]]] = ..., message_kind_name: _Optional[str] = ...) -> None: ...

class PostRequest(_message.Message):
    __slots__ = ("channel", "item", "idempotency_key", "after", "caused_by")
    CHANNEL_FIELD_NUMBER: _ClassVar[int]
    ITEM_FIELD_NUMBER: _ClassVar[int]
    IDEMPOTENCY_KEY_FIELD_NUMBER: _ClassVar[int]
    AFTER_FIELD_NUMBER: _ClassVar[int]
    CAUSED_BY_FIELD_NUMBER: _ClassVar[int]
    channel: str
    item: ItemDraft
    idempotency_key: str
    after: str
    caused_by: str
    def __init__(self, channel: _Optional[str] = ..., item: _Optional[_Union[ItemDraft, _Mapping]] = ..., idempotency_key: _Optional[str] = ..., after: _Optional[str] = ..., caused_by: _Optional[str] = ...) -> None: ...

class PostResponse(_message.Message):
    __slots__ = ("header", "item", "duplicate", "deliveries")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    ITEM_FIELD_NUMBER: _ClassVar[int]
    DUPLICATE_FIELD_NUMBER: _ClassVar[int]
    DELIVERIES_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    item: _types_pb2.Item
    duplicate: bool
    deliveries: _containers.RepeatedCompositeFieldContainer[_types_pb2.Delivery]
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., item: _Optional[_Union[_types_pb2.Item, _Mapping]] = ..., duplicate: bool = ..., deliveries: _Optional[_Iterable[_Union[_types_pb2.Delivery, _Mapping]]] = ...) -> None: ...

class ReplyRequest(_message.Message):
    __slots__ = ("to_item", "item", "idempotency_key", "after", "caused_by", "claim_token")
    TO_ITEM_FIELD_NUMBER: _ClassVar[int]
    ITEM_FIELD_NUMBER: _ClassVar[int]
    IDEMPOTENCY_KEY_FIELD_NUMBER: _ClassVar[int]
    AFTER_FIELD_NUMBER: _ClassVar[int]
    CAUSED_BY_FIELD_NUMBER: _ClassVar[int]
    CLAIM_TOKEN_FIELD_NUMBER: _ClassVar[int]
    to_item: str
    item: ItemDraft
    idempotency_key: str
    after: str
    caused_by: str
    claim_token: int
    def __init__(self, to_item: _Optional[str] = ..., item: _Optional[_Union[ItemDraft, _Mapping]] = ..., idempotency_key: _Optional[str] = ..., after: _Optional[str] = ..., caused_by: _Optional[str] = ..., claim_token: _Optional[int] = ...) -> None: ...

class ReplyResponse(_message.Message):
    __slots__ = ("header", "item", "duplicate", "deliveries")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    ITEM_FIELD_NUMBER: _ClassVar[int]
    DUPLICATE_FIELD_NUMBER: _ClassVar[int]
    DELIVERIES_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    item: _types_pb2.Item
    duplicate: bool
    deliveries: _containers.RepeatedCompositeFieldContainer[_types_pb2.Delivery]
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., item: _Optional[_Union[_types_pb2.Item, _Mapping]] = ..., duplicate: bool = ..., deliveries: _Optional[_Iterable[_Union[_types_pb2.Delivery, _Mapping]]] = ...) -> None: ...

class EditRequest(_message.Message):
    __slots__ = ("item", "title", "text", "data", "replace_data", "refs", "replace_refs", "to", "replace_to", "if_revision")
    ITEM_FIELD_NUMBER: _ClassVar[int]
    TITLE_FIELD_NUMBER: _ClassVar[int]
    TEXT_FIELD_NUMBER: _ClassVar[int]
    DATA_FIELD_NUMBER: _ClassVar[int]
    REPLACE_DATA_FIELD_NUMBER: _ClassVar[int]
    REFS_FIELD_NUMBER: _ClassVar[int]
    REPLACE_REFS_FIELD_NUMBER: _ClassVar[int]
    TO_FIELD_NUMBER: _ClassVar[int]
    REPLACE_TO_FIELD_NUMBER: _ClassVar[int]
    IF_REVISION_FIELD_NUMBER: _ClassVar[int]
    item: str
    title: str
    text: str
    data: _containers.RepeatedCompositeFieldContainer[_types_pb2.DataBlock]
    replace_data: bool
    refs: _containers.RepeatedCompositeFieldContainer[_types_pb2.Ref]
    replace_refs: bool
    to: _containers.RepeatedCompositeFieldContainer[_types_pb2.Actor]
    replace_to: bool
    if_revision: int
    def __init__(self, item: _Optional[str] = ..., title: _Optional[str] = ..., text: _Optional[str] = ..., data: _Optional[_Iterable[_Union[_types_pb2.DataBlock, _Mapping]]] = ..., replace_data: bool = ..., refs: _Optional[_Iterable[_Union[_types_pb2.Ref, _Mapping]]] = ..., replace_refs: bool = ..., to: _Optional[_Iterable[_Union[_types_pb2.Actor, _Mapping]]] = ..., replace_to: bool = ..., if_revision: _Optional[int] = ...) -> None: ...

class EditResponse(_message.Message):
    __slots__ = ("header", "item")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    ITEM_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    item: _types_pb2.Item
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., item: _Optional[_Union[_types_pb2.Item, _Mapping]] = ...) -> None: ...

class DeleteRequest(_message.Message):
    __slots__ = ("item", "if_revision")
    ITEM_FIELD_NUMBER: _ClassVar[int]
    IF_REVISION_FIELD_NUMBER: _ClassVar[int]
    item: str
    if_revision: int
    def __init__(self, item: _Optional[str] = ..., if_revision: _Optional[int] = ...) -> None: ...

class DeleteResponse(_message.Message):
    __slots__ = ("header", "item")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    ITEM_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    item: _types_pb2.Item
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., item: _Optional[_Union[_types_pb2.Item, _Mapping]] = ...) -> None: ...

class ReactRequest(_message.Message):
    __slots__ = ("item", "reaction", "remove")
    ITEM_FIELD_NUMBER: _ClassVar[int]
    REACTION_FIELD_NUMBER: _ClassVar[int]
    REMOVE_FIELD_NUMBER: _ClassVar[int]
    item: str
    reaction: str
    remove: bool
    def __init__(self, item: _Optional[str] = ..., reaction: _Optional[str] = ..., remove: bool = ...) -> None: ...

class ReactResponse(_message.Message):
    __slots__ = ("header", "item")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    ITEM_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    item: _types_pb2.Item
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., item: _Optional[_Union[_types_pb2.Item, _Mapping]] = ...) -> None: ...

class LabelRequest(_message.Message):
    __slots__ = ("item", "set", "unset", "expect", "if_revision")
    class SetEntry(_message.Message):
        __slots__ = ("key", "value")
        KEY_FIELD_NUMBER: _ClassVar[int]
        VALUE_FIELD_NUMBER: _ClassVar[int]
        key: str
        value: str
        def __init__(self, key: _Optional[str] = ..., value: _Optional[str] = ...) -> None: ...
    ITEM_FIELD_NUMBER: _ClassVar[int]
    SET_FIELD_NUMBER: _ClassVar[int]
    UNSET_FIELD_NUMBER: _ClassVar[int]
    EXPECT_FIELD_NUMBER: _ClassVar[int]
    IF_REVISION_FIELD_NUMBER: _ClassVar[int]
    item: str
    set: _containers.ScalarMap[str, str]
    unset: _containers.RepeatedScalarFieldContainer[str]
    expect: _containers.RepeatedCompositeFieldContainer[_types_pb2.LabelExpectation]
    if_revision: int
    def __init__(self, item: _Optional[str] = ..., set: _Optional[_Mapping[str, str]] = ..., unset: _Optional[_Iterable[str]] = ..., expect: _Optional[_Iterable[_Union[_types_pb2.LabelExpectation, _Mapping]]] = ..., if_revision: _Optional[int] = ...) -> None: ...

class LabelResponse(_message.Message):
    __slots__ = ("header", "item")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    ITEM_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    item: _types_pb2.Item
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., item: _Optional[_Union[_types_pb2.Item, _Mapping]] = ...) -> None: ...

class GetItemRequest(_message.Message):
    __slots__ = ("item",)
    ITEM_FIELD_NUMBER: _ClassVar[int]
    item: str
    def __init__(self, item: _Optional[str] = ...) -> None: ...

class GetItemResponse(_message.Message):
    __slots__ = ("header", "item")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    ITEM_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    item: _types_pb2.Item
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., item: _Optional[_Union[_types_pb2.Item, _Mapping]] = ...) -> None: ...

class ReadRequest(_message.Message):
    __slots__ = ("channel", "thread", "after", "before", "limit", "from_start", "labels", "refs", "authors", "kinds")
    CHANNEL_FIELD_NUMBER: _ClassVar[int]
    THREAD_FIELD_NUMBER: _ClassVar[int]
    AFTER_FIELD_NUMBER: _ClassVar[int]
    BEFORE_FIELD_NUMBER: _ClassVar[int]
    LIMIT_FIELD_NUMBER: _ClassVar[int]
    FROM_START_FIELD_NUMBER: _ClassVar[int]
    LABELS_FIELD_NUMBER: _ClassVar[int]
    REFS_FIELD_NUMBER: _ClassVar[int]
    AUTHORS_FIELD_NUMBER: _ClassVar[int]
    KINDS_FIELD_NUMBER: _ClassVar[int]
    channel: str
    thread: str
    after: str
    before: str
    limit: int
    from_start: bool
    labels: _containers.RepeatedScalarFieldContainer[str]
    refs: _containers.RepeatedScalarFieldContainer[str]
    authors: _containers.RepeatedScalarFieldContainer[str]
    kinds: _containers.RepeatedScalarFieldContainer[str]
    def __init__(self, channel: _Optional[str] = ..., thread: _Optional[str] = ..., after: _Optional[str] = ..., before: _Optional[str] = ..., limit: _Optional[int] = ..., from_start: bool = ..., labels: _Optional[_Iterable[str]] = ..., refs: _Optional[_Iterable[str]] = ..., authors: _Optional[_Iterable[str]] = ..., kinds: _Optional[_Iterable[str]] = ...) -> None: ...

class ReadResponse(_message.Message):
    __slots__ = ("header", "items", "more")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    ITEMS_FIELD_NUMBER: _ClassVar[int]
    MORE_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    items: _containers.RepeatedCompositeFieldContainer[_types_pb2.Item]
    more: bool
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., items: _Optional[_Iterable[_Union[_types_pb2.Item, _Mapping]]] = ..., more: bool = ...) -> None: ...

class ThreadsRequest(_message.Message):
    __slots__ = ("channel", "before", "limit", "labels", "refs", "authors", "kinds", "task_states")
    CHANNEL_FIELD_NUMBER: _ClassVar[int]
    BEFORE_FIELD_NUMBER: _ClassVar[int]
    LIMIT_FIELD_NUMBER: _ClassVar[int]
    LABELS_FIELD_NUMBER: _ClassVar[int]
    REFS_FIELD_NUMBER: _ClassVar[int]
    AUTHORS_FIELD_NUMBER: _ClassVar[int]
    KINDS_FIELD_NUMBER: _ClassVar[int]
    TASK_STATES_FIELD_NUMBER: _ClassVar[int]
    channel: str
    before: str
    limit: int
    labels: _containers.RepeatedScalarFieldContainer[str]
    refs: _containers.RepeatedScalarFieldContainer[str]
    authors: _containers.RepeatedScalarFieldContainer[str]
    kinds: _containers.RepeatedScalarFieldContainer[str]
    task_states: _containers.RepeatedScalarFieldContainer[_types_pb2.TaskState]
    def __init__(self, channel: _Optional[str] = ..., before: _Optional[str] = ..., limit: _Optional[int] = ..., labels: _Optional[_Iterable[str]] = ..., refs: _Optional[_Iterable[str]] = ..., authors: _Optional[_Iterable[str]] = ..., kinds: _Optional[_Iterable[str]] = ..., task_states: _Optional[_Iterable[_Union[_types_pb2.TaskState, str]]] = ...) -> None: ...

class ThreadsResponse(_message.Message):
    __slots__ = ("header", "threads", "more", "next")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    THREADS_FIELD_NUMBER: _ClassVar[int]
    MORE_FIELD_NUMBER: _ClassVar[int]
    NEXT_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    threads: _containers.RepeatedCompositeFieldContainer[_types_pb2.ThreadSummary]
    more: bool
    next: str
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., threads: _Optional[_Iterable[_Union[_types_pb2.ThreadSummary, _Mapping]]] = ..., more: bool = ..., next: _Optional[str] = ...) -> None: ...

class RegisterSchemaRequest(_message.Message):
    __slots__ = ("name", "version", "document", "idempotency_key")
    NAME_FIELD_NUMBER: _ClassVar[int]
    VERSION_FIELD_NUMBER: _ClassVar[int]
    DOCUMENT_FIELD_NUMBER: _ClassVar[int]
    IDEMPOTENCY_KEY_FIELD_NUMBER: _ClassVar[int]
    name: str
    version: int
    document: _struct_pb2.Struct
    idempotency_key: str
    def __init__(self, name: _Optional[str] = ..., version: _Optional[int] = ..., document: _Optional[_Union[_struct_pb2.Struct, _Mapping]] = ..., idempotency_key: _Optional[str] = ...) -> None: ...

class RegisterSchemaResponse(_message.Message):
    __slots__ = ("header", "schema", "existed")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    SCHEMA_FIELD_NUMBER: _ClassVar[int]
    EXISTED_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    schema: _types_pb2.Schema
    existed: bool
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., schema: _Optional[_Union[_types_pb2.Schema, _Mapping]] = ..., existed: bool = ...) -> None: ...

class GetSchemaRequest(_message.Message):
    __slots__ = ("name", "version")
    NAME_FIELD_NUMBER: _ClassVar[int]
    VERSION_FIELD_NUMBER: _ClassVar[int]
    name: str
    version: int
    def __init__(self, name: _Optional[str] = ..., version: _Optional[int] = ...) -> None: ...

class GetSchemaResponse(_message.Message):
    __slots__ = ("header", "schema")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    SCHEMA_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    schema: _types_pb2.Schema
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., schema: _Optional[_Union[_types_pb2.Schema, _Mapping]] = ...) -> None: ...

class ListSchemasRequest(_message.Message):
    __slots__ = ("prefix",)
    PREFIX_FIELD_NUMBER: _ClassVar[int]
    prefix: str
    def __init__(self, prefix: _Optional[str] = ...) -> None: ...

class ListSchemasResponse(_message.Message):
    __slots__ = ("header", "schemas")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    SCHEMAS_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    schemas: _containers.RepeatedCompositeFieldContainer[_types_pb2.Schema]
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., schemas: _Optional[_Iterable[_Union[_types_pb2.Schema, _Mapping]]] = ...) -> None: ...

class TaskDraft(_message.Message):
    __slots__ = ("title", "text", "labels", "data", "refs", "owner", "pinned", "acceptance", "scope", "max_attempts", "needs", "parent")
    class LabelsEntry(_message.Message):
        __slots__ = ("key", "value")
        KEY_FIELD_NUMBER: _ClassVar[int]
        VALUE_FIELD_NUMBER: _ClassVar[int]
        key: str
        value: str
        def __init__(self, key: _Optional[str] = ..., value: _Optional[str] = ...) -> None: ...
    TITLE_FIELD_NUMBER: _ClassVar[int]
    TEXT_FIELD_NUMBER: _ClassVar[int]
    LABELS_FIELD_NUMBER: _ClassVar[int]
    DATA_FIELD_NUMBER: _ClassVar[int]
    REFS_FIELD_NUMBER: _ClassVar[int]
    OWNER_FIELD_NUMBER: _ClassVar[int]
    PINNED_FIELD_NUMBER: _ClassVar[int]
    ACCEPTANCE_FIELD_NUMBER: _ClassVar[int]
    SCOPE_FIELD_NUMBER: _ClassVar[int]
    MAX_ATTEMPTS_FIELD_NUMBER: _ClassVar[int]
    NEEDS_FIELD_NUMBER: _ClassVar[int]
    PARENT_FIELD_NUMBER: _ClassVar[int]
    title: str
    text: str
    labels: _containers.ScalarMap[str, str]
    data: _containers.RepeatedCompositeFieldContainer[_types_pb2.DataBlock]
    refs: _containers.RepeatedCompositeFieldContainer[_types_pb2.Ref]
    owner: _types_pb2.Actor
    pinned: _types_pb2.Actor
    acceptance: _types_pb2.Acceptance
    scope: _containers.RepeatedScalarFieldContainer[str]
    max_attempts: int
    needs: _containers.RepeatedScalarFieldContainer[str]
    parent: str
    def __init__(self, title: _Optional[str] = ..., text: _Optional[str] = ..., labels: _Optional[_Mapping[str, str]] = ..., data: _Optional[_Iterable[_Union[_types_pb2.DataBlock, _Mapping]]] = ..., refs: _Optional[_Iterable[_Union[_types_pb2.Ref, _Mapping]]] = ..., owner: _Optional[_Union[_types_pb2.Actor, _Mapping]] = ..., pinned: _Optional[_Union[_types_pb2.Actor, _Mapping]] = ..., acceptance: _Optional[_Union[_types_pb2.Acceptance, _Mapping]] = ..., scope: _Optional[_Iterable[str]] = ..., max_attempts: _Optional[int] = ..., needs: _Optional[_Iterable[str]] = ..., parent: _Optional[str] = ...) -> None: ...

class CreateTaskRequest(_message.Message):
    __slots__ = ("channel", "task", "idempotency_key")
    CHANNEL_FIELD_NUMBER: _ClassVar[int]
    TASK_FIELD_NUMBER: _ClassVar[int]
    IDEMPOTENCY_KEY_FIELD_NUMBER: _ClassVar[int]
    channel: str
    task: TaskDraft
    idempotency_key: str
    def __init__(self, channel: _Optional[str] = ..., task: _Optional[_Union[TaskDraft, _Mapping]] = ..., idempotency_key: _Optional[str] = ...) -> None: ...

class CreateTaskResponse(_message.Message):
    __slots__ = ("header", "task", "edges")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    TASK_FIELD_NUMBER: _ClassVar[int]
    EDGES_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    task: _types_pb2.Item
    edges: _containers.RepeatedCompositeFieldContainer[_types_pb2.Edge]
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., task: _Optional[_Union[_types_pb2.Item, _Mapping]] = ..., edges: _Optional[_Iterable[_Union[_types_pb2.Edge, _Mapping]]] = ...) -> None: ...

class PlannedTask(_message.Message):
    __slots__ = ("key", "task")
    KEY_FIELD_NUMBER: _ClassVar[int]
    TASK_FIELD_NUMBER: _ClassVar[int]
    key: str
    task: TaskDraft
    def __init__(self, key: _Optional[str] = ..., task: _Optional[_Union[TaskDraft, _Mapping]] = ...) -> None: ...

class PlannedEdge(_message.Message):
    __slots__ = ("from_item", "to_item", "type")
    FROM_ITEM_FIELD_NUMBER: _ClassVar[int]
    TO_ITEM_FIELD_NUMBER: _ClassVar[int]
    TYPE_FIELD_NUMBER: _ClassVar[int]
    from_item: str
    to_item: str
    type: str
    def __init__(self, from_item: _Optional[str] = ..., to_item: _Optional[str] = ..., type: _Optional[str] = ...) -> None: ...

class PlanTasksRequest(_message.Message):
    __slots__ = ("channel", "tasks", "edges", "idempotency_key")
    CHANNEL_FIELD_NUMBER: _ClassVar[int]
    TASKS_FIELD_NUMBER: _ClassVar[int]
    EDGES_FIELD_NUMBER: _ClassVar[int]
    IDEMPOTENCY_KEY_FIELD_NUMBER: _ClassVar[int]
    channel: str
    tasks: _containers.RepeatedCompositeFieldContainer[PlannedTask]
    edges: _containers.RepeatedCompositeFieldContainer[PlannedEdge]
    idempotency_key: str
    def __init__(self, channel: _Optional[str] = ..., tasks: _Optional[_Iterable[_Union[PlannedTask, _Mapping]]] = ..., edges: _Optional[_Iterable[_Union[PlannedEdge, _Mapping]]] = ..., idempotency_key: _Optional[str] = ...) -> None: ...

class PlanTasksResponse(_message.Message):
    __slots__ = ("header", "ids", "tasks", "edges")
    class IdsEntry(_message.Message):
        __slots__ = ("key", "value")
        KEY_FIELD_NUMBER: _ClassVar[int]
        VALUE_FIELD_NUMBER: _ClassVar[int]
        key: str
        value: str
        def __init__(self, key: _Optional[str] = ..., value: _Optional[str] = ...) -> None: ...
    HEADER_FIELD_NUMBER: _ClassVar[int]
    IDS_FIELD_NUMBER: _ClassVar[int]
    TASKS_FIELD_NUMBER: _ClassVar[int]
    EDGES_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    ids: _containers.ScalarMap[str, str]
    tasks: _containers.RepeatedCompositeFieldContainer[_types_pb2.Item]
    edges: _containers.RepeatedCompositeFieldContainer[_types_pb2.Edge]
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., ids: _Optional[_Mapping[str, str]] = ..., tasks: _Optional[_Iterable[_Union[_types_pb2.Item, _Mapping]]] = ..., edges: _Optional[_Iterable[_Union[_types_pb2.Edge, _Mapping]]] = ...) -> None: ...

class ListTasksRequest(_message.Message):
    __slots__ = ("channel", "states", "owner", "holder", "labels", "before", "limit")
    CHANNEL_FIELD_NUMBER: _ClassVar[int]
    STATES_FIELD_NUMBER: _ClassVar[int]
    OWNER_FIELD_NUMBER: _ClassVar[int]
    HOLDER_FIELD_NUMBER: _ClassVar[int]
    LABELS_FIELD_NUMBER: _ClassVar[int]
    BEFORE_FIELD_NUMBER: _ClassVar[int]
    LIMIT_FIELD_NUMBER: _ClassVar[int]
    channel: str
    states: _containers.RepeatedScalarFieldContainer[_types_pb2.TaskState]
    owner: str
    holder: str
    labels: _containers.RepeatedScalarFieldContainer[str]
    before: str
    limit: int
    def __init__(self, channel: _Optional[str] = ..., states: _Optional[_Iterable[_Union[_types_pb2.TaskState, str]]] = ..., owner: _Optional[str] = ..., holder: _Optional[str] = ..., labels: _Optional[_Iterable[str]] = ..., before: _Optional[str] = ..., limit: _Optional[int] = ...) -> None: ...

class ListTasksResponse(_message.Message):
    __slots__ = ("header", "tasks", "more")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    TASKS_FIELD_NUMBER: _ClassVar[int]
    MORE_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    tasks: _containers.RepeatedCompositeFieldContainer[_types_pb2.Item]
    more: bool
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., tasks: _Optional[_Iterable[_Union[_types_pb2.Item, _Mapping]]] = ..., more: bool = ...) -> None: ...

class ReadyTasksRequest(_message.Message):
    __slots__ = ("channel", "labels", "limit")
    CHANNEL_FIELD_NUMBER: _ClassVar[int]
    LABELS_FIELD_NUMBER: _ClassVar[int]
    LIMIT_FIELD_NUMBER: _ClassVar[int]
    channel: str
    labels: _containers.RepeatedScalarFieldContainer[str]
    limit: int
    def __init__(self, channel: _Optional[str] = ..., labels: _Optional[_Iterable[str]] = ..., limit: _Optional[int] = ...) -> None: ...

class ReadyTasksResponse(_message.Message):
    __slots__ = ("header", "tasks")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    TASKS_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    tasks: _containers.RepeatedCompositeFieldContainer[_types_pb2.Item]
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., tasks: _Optional[_Iterable[_Union[_types_pb2.Item, _Mapping]]] = ...) -> None: ...

class ClaimTaskRequest(_message.Message):
    __slots__ = ("task", "ready_in", "labels", "lease_ms", "wait_ms", "idempotency_key")
    TASK_FIELD_NUMBER: _ClassVar[int]
    READY_IN_FIELD_NUMBER: _ClassVar[int]
    LABELS_FIELD_NUMBER: _ClassVar[int]
    LEASE_MS_FIELD_NUMBER: _ClassVar[int]
    WAIT_MS_FIELD_NUMBER: _ClassVar[int]
    IDEMPOTENCY_KEY_FIELD_NUMBER: _ClassVar[int]
    task: str
    ready_in: str
    labels: _containers.RepeatedScalarFieldContainer[str]
    lease_ms: int
    wait_ms: int
    idempotency_key: str
    def __init__(self, task: _Optional[str] = ..., ready_in: _Optional[str] = ..., labels: _Optional[_Iterable[str]] = ..., lease_ms: _Optional[int] = ..., wait_ms: _Optional[int] = ..., idempotency_key: _Optional[str] = ...) -> None: ...

class ClaimTaskResponse(_message.Message):
    __slots__ = ("header", "task", "claim")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    TASK_FIELD_NUMBER: _ClassVar[int]
    CLAIM_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    task: _types_pb2.Item
    claim: _types_pb2.Claim
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., task: _Optional[_Union[_types_pb2.Item, _Mapping]] = ..., claim: _Optional[_Union[_types_pb2.Claim, _Mapping]] = ...) -> None: ...

class RenewClaimRequest(_message.Message):
    __slots__ = ("task", "claim_token", "lease_ms", "progress", "phase")
    TASK_FIELD_NUMBER: _ClassVar[int]
    CLAIM_TOKEN_FIELD_NUMBER: _ClassVar[int]
    LEASE_MS_FIELD_NUMBER: _ClassVar[int]
    PROGRESS_FIELD_NUMBER: _ClassVar[int]
    PHASE_FIELD_NUMBER: _ClassVar[int]
    task: str
    claim_token: int
    lease_ms: int
    progress: str
    phase: _types_pb2.Phase
    def __init__(self, task: _Optional[str] = ..., claim_token: _Optional[int] = ..., lease_ms: _Optional[int] = ..., progress: _Optional[str] = ..., phase: _Optional[_Union[_types_pb2.Phase, str]] = ...) -> None: ...

class RenewClaimResponse(_message.Message):
    __slots__ = ("header", "claim", "state")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    CLAIM_FIELD_NUMBER: _ClassVar[int]
    STATE_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    claim: _types_pb2.Claim
    state: _types_pb2.TaskState
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., claim: _Optional[_Union[_types_pb2.Claim, _Mapping]] = ..., state: _Optional[_Union[_types_pb2.TaskState, str]] = ...) -> None: ...

class ReleaseClaimRequest(_message.Message):
    __slots__ = ("task", "claim_token", "reason", "phase")
    TASK_FIELD_NUMBER: _ClassVar[int]
    CLAIM_TOKEN_FIELD_NUMBER: _ClassVar[int]
    REASON_FIELD_NUMBER: _ClassVar[int]
    PHASE_FIELD_NUMBER: _ClassVar[int]
    task: str
    claim_token: int
    reason: str
    phase: _types_pb2.Phase
    def __init__(self, task: _Optional[str] = ..., claim_token: _Optional[int] = ..., reason: _Optional[str] = ..., phase: _Optional[_Union[_types_pb2.Phase, str]] = ...) -> None: ...

class ReleaseClaimResponse(_message.Message):
    __slots__ = ("header", "task")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    TASK_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    task: _types_pb2.Item
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., task: _Optional[_Union[_types_pb2.Item, _Mapping]] = ...) -> None: ...

class BlockTaskRequest(_message.Message):
    __slots__ = ("task", "claim_token", "ask", "lease_ms", "idempotency_key")
    TASK_FIELD_NUMBER: _ClassVar[int]
    CLAIM_TOKEN_FIELD_NUMBER: _ClassVar[int]
    ASK_FIELD_NUMBER: _ClassVar[int]
    LEASE_MS_FIELD_NUMBER: _ClassVar[int]
    IDEMPOTENCY_KEY_FIELD_NUMBER: _ClassVar[int]
    task: str
    claim_token: int
    ask: ItemDraft
    lease_ms: int
    idempotency_key: str
    def __init__(self, task: _Optional[str] = ..., claim_token: _Optional[int] = ..., ask: _Optional[_Union[ItemDraft, _Mapping]] = ..., lease_ms: _Optional[int] = ..., idempotency_key: _Optional[str] = ...) -> None: ...

class BlockTaskResponse(_message.Message):
    __slots__ = ("header", "task", "ask", "deliveries")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    TASK_FIELD_NUMBER: _ClassVar[int]
    ASK_FIELD_NUMBER: _ClassVar[int]
    DELIVERIES_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    task: _types_pb2.Item
    ask: _types_pb2.Item
    deliveries: _containers.RepeatedCompositeFieldContainer[_types_pb2.Delivery]
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., task: _Optional[_Union[_types_pb2.Item, _Mapping]] = ..., ask: _Optional[_Union[_types_pb2.Item, _Mapping]] = ..., deliveries: _Optional[_Iterable[_Union[_types_pb2.Delivery, _Mapping]]] = ...) -> None: ...

class UnblockTaskRequest(_message.Message):
    __slots__ = ("task", "claim_token")
    TASK_FIELD_NUMBER: _ClassVar[int]
    CLAIM_TOKEN_FIELD_NUMBER: _ClassVar[int]
    task: str
    claim_token: int
    def __init__(self, task: _Optional[str] = ..., claim_token: _Optional[int] = ...) -> None: ...

class UnblockTaskResponse(_message.Message):
    __slots__ = ("header", "task")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    TASK_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    task: _types_pb2.Item
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., task: _Optional[_Union[_types_pb2.Item, _Mapping]] = ...) -> None: ...

class CompleteTaskRequest(_message.Message):
    __slots__ = ("task", "claim_token", "result", "if_revision")
    TASK_FIELD_NUMBER: _ClassVar[int]
    CLAIM_TOKEN_FIELD_NUMBER: _ClassVar[int]
    RESULT_FIELD_NUMBER: _ClassVar[int]
    IF_REVISION_FIELD_NUMBER: _ClassVar[int]
    task: str
    claim_token: int
    result: _types_pb2.TaskResult
    if_revision: int
    def __init__(self, task: _Optional[str] = ..., claim_token: _Optional[int] = ..., result: _Optional[_Union[_types_pb2.TaskResult, _Mapping]] = ..., if_revision: _Optional[int] = ...) -> None: ...

class CompleteTaskResponse(_message.Message):
    __slots__ = ("header", "task", "readied")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    TASK_FIELD_NUMBER: _ClassVar[int]
    READIED_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    task: _types_pb2.Item
    readied: _containers.RepeatedScalarFieldContainer[str]
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., task: _Optional[_Union[_types_pb2.Item, _Mapping]] = ..., readied: _Optional[_Iterable[str]] = ...) -> None: ...

class FailTaskRequest(_message.Message):
    __slots__ = ("task", "claim_token", "result", "if_revision")
    TASK_FIELD_NUMBER: _ClassVar[int]
    CLAIM_TOKEN_FIELD_NUMBER: _ClassVar[int]
    RESULT_FIELD_NUMBER: _ClassVar[int]
    IF_REVISION_FIELD_NUMBER: _ClassVar[int]
    task: str
    claim_token: int
    result: _types_pb2.TaskResult
    if_revision: int
    def __init__(self, task: _Optional[str] = ..., claim_token: _Optional[int] = ..., result: _Optional[_Union[_types_pb2.TaskResult, _Mapping]] = ..., if_revision: _Optional[int] = ...) -> None: ...

class FailTaskResponse(_message.Message):
    __slots__ = ("header", "task")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    TASK_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    task: _types_pb2.Item
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., task: _Optional[_Union[_types_pb2.Item, _Mapping]] = ...) -> None: ...

class CancelTaskRequest(_message.Message):
    __slots__ = ("task", "reason", "if_revision")
    TASK_FIELD_NUMBER: _ClassVar[int]
    REASON_FIELD_NUMBER: _ClassVar[int]
    IF_REVISION_FIELD_NUMBER: _ClassVar[int]
    task: str
    reason: str
    if_revision: int
    def __init__(self, task: _Optional[str] = ..., reason: _Optional[str] = ..., if_revision: _Optional[int] = ...) -> None: ...

class CancelTaskResponse(_message.Message):
    __slots__ = ("header", "task")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    TASK_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    task: _types_pb2.Item
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., task: _Optional[_Union[_types_pb2.Item, _Mapping]] = ...) -> None: ...

class AssignTaskRequest(_message.Message):
    __slots__ = ("task", "owner", "pinned", "unpin", "max_attempts", "if_revision")
    TASK_FIELD_NUMBER: _ClassVar[int]
    OWNER_FIELD_NUMBER: _ClassVar[int]
    PINNED_FIELD_NUMBER: _ClassVar[int]
    UNPIN_FIELD_NUMBER: _ClassVar[int]
    MAX_ATTEMPTS_FIELD_NUMBER: _ClassVar[int]
    IF_REVISION_FIELD_NUMBER: _ClassVar[int]
    task: str
    owner: _types_pb2.Actor
    pinned: _types_pb2.Actor
    unpin: bool
    max_attempts: int
    if_revision: int
    def __init__(self, task: _Optional[str] = ..., owner: _Optional[_Union[_types_pb2.Actor, _Mapping]] = ..., pinned: _Optional[_Union[_types_pb2.Actor, _Mapping]] = ..., unpin: bool = ..., max_attempts: _Optional[int] = ..., if_revision: _Optional[int] = ...) -> None: ...

class AssignTaskResponse(_message.Message):
    __slots__ = ("header", "task")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    TASK_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    task: _types_pb2.Item
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., task: _Optional[_Union[_types_pb2.Item, _Mapping]] = ...) -> None: ...

class LinkRequest(_message.Message):
    __slots__ = ("from_item", "to_item", "type", "data", "idempotency_key")
    FROM_ITEM_FIELD_NUMBER: _ClassVar[int]
    TO_ITEM_FIELD_NUMBER: _ClassVar[int]
    TYPE_FIELD_NUMBER: _ClassVar[int]
    DATA_FIELD_NUMBER: _ClassVar[int]
    IDEMPOTENCY_KEY_FIELD_NUMBER: _ClassVar[int]
    from_item: str
    to_item: str
    type: str
    data: _struct_pb2.Struct
    idempotency_key: str
    def __init__(self, from_item: _Optional[str] = ..., to_item: _Optional[str] = ..., type: _Optional[str] = ..., data: _Optional[_Union[_struct_pb2.Struct, _Mapping]] = ..., idempotency_key: _Optional[str] = ...) -> None: ...

class LinkResponse(_message.Message):
    __slots__ = ("header", "edge", "existed")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    EDGE_FIELD_NUMBER: _ClassVar[int]
    EXISTED_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    edge: _types_pb2.Edge
    existed: bool
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., edge: _Optional[_Union[_types_pb2.Edge, _Mapping]] = ..., existed: bool = ...) -> None: ...

class UnlinkRequest(_message.Message):
    __slots__ = ("edge", "ends")
    EDGE_FIELD_NUMBER: _ClassVar[int]
    ENDS_FIELD_NUMBER: _ClassVar[int]
    edge: str
    ends: PlannedEdge
    def __init__(self, edge: _Optional[str] = ..., ends: _Optional[_Union[PlannedEdge, _Mapping]] = ...) -> None: ...

class UnlinkResponse(_message.Message):
    __slots__ = ("header", "edge", "readied")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    EDGE_FIELD_NUMBER: _ClassVar[int]
    READIED_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    edge: _types_pb2.Edge
    readied: _containers.RepeatedScalarFieldContainer[str]
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., edge: _Optional[_Union[_types_pb2.Edge, _Mapping]] = ..., readied: _Optional[_Iterable[str]] = ...) -> None: ...

class InboxRequest(_message.Message):
    __slots__ = ("budget_bytes", "due_only")
    BUDGET_BYTES_FIELD_NUMBER: _ClassVar[int]
    DUE_ONLY_FIELD_NUMBER: _ClassVar[int]
    budget_bytes: int
    due_only: bool
    def __init__(self, budget_bytes: _Optional[int] = ..., due_only: bool = ...) -> None: ...

class InboxResponse(_message.Message):
    __slots__ = ("header", "wakes", "digest", "read_cursors", "mentions", "following")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    WAKES_FIELD_NUMBER: _ClassVar[int]
    DIGEST_FIELD_NUMBER: _ClassVar[int]
    READ_CURSORS_FIELD_NUMBER: _ClassVar[int]
    MENTIONS_FIELD_NUMBER: _ClassVar[int]
    FOLLOWING_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    wakes: _containers.RepeatedCompositeFieldContainer[_types_pb2.Wake]
    digest: _types_pb2.Digest
    read_cursors: _containers.RepeatedCompositeFieldContainer[_types_pb2.ReadCursor]
    mentions: int
    following: _containers.RepeatedCompositeFieldContainer[_types_pb2.ThreadSummary]
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., wakes: _Optional[_Iterable[_Union[_types_pb2.Wake, _Mapping]]] = ..., digest: _Optional[_Union[_types_pb2.Digest, _Mapping]] = ..., read_cursors: _Optional[_Iterable[_Union[_types_pb2.ReadCursor, _Mapping]]] = ..., mentions: _Optional[int] = ..., following: _Optional[_Iterable[_Union[_types_pb2.ThreadSummary, _Mapping]]] = ...) -> None: ...

class AckInboxRequest(_message.Message):
    __slots__ = ("wakes", "read_cursors", "read_all_to")
    WAKES_FIELD_NUMBER: _ClassVar[int]
    READ_CURSORS_FIELD_NUMBER: _ClassVar[int]
    READ_ALL_TO_FIELD_NUMBER: _ClassVar[int]
    wakes: _containers.RepeatedScalarFieldContainer[str]
    read_cursors: _containers.RepeatedCompositeFieldContainer[_types_pb2.ReadCursor]
    read_all_to: str
    def __init__(self, wakes: _Optional[_Iterable[str]] = ..., read_cursors: _Optional[_Iterable[_Union[_types_pb2.ReadCursor, _Mapping]]] = ..., read_all_to: _Optional[str] = ...) -> None: ...

class AckInboxResponse(_message.Message):
    __slots__ = ("header", "read_cursors")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    READ_CURSORS_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    read_cursors: _containers.RepeatedCompositeFieldContainer[_types_pb2.ReadCursor]
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., read_cursors: _Optional[_Iterable[_Union[_types_pb2.ReadCursor, _Mapping]]] = ...) -> None: ...

class SetPresenceRequest(_message.Message):
    __slots__ = ("presence", "session")
    PRESENCE_FIELD_NUMBER: _ClassVar[int]
    SESSION_FIELD_NUMBER: _ClassVar[int]
    presence: _types_pb2.Presence
    session: str
    def __init__(self, presence: _Optional[_Union[_types_pb2.Presence, str]] = ..., session: _Optional[str] = ...) -> None: ...

class SetPresenceResponse(_message.Message):
    __slots__ = ("header",)
    HEADER_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ...) -> None: ...

class MarkReadRequest(_message.Message):
    __slots__ = ("thread", "cursor")
    THREAD_FIELD_NUMBER: _ClassVar[int]
    CURSOR_FIELD_NUMBER: _ClassVar[int]
    thread: str
    cursor: str
    def __init__(self, thread: _Optional[str] = ..., cursor: _Optional[str] = ...) -> None: ...

class MarkReadResponse(_message.Message):
    __slots__ = ("header", "thread", "channel", "cursor", "unread")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    THREAD_FIELD_NUMBER: _ClassVar[int]
    CHANNEL_FIELD_NUMBER: _ClassVar[int]
    CURSOR_FIELD_NUMBER: _ClassVar[int]
    UNREAD_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    thread: str
    channel: str
    cursor: str
    unread: int
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., thread: _Optional[str] = ..., channel: _Optional[str] = ..., cursor: _Optional[str] = ..., unread: _Optional[int] = ...) -> None: ...

class FollowRequest(_message.Message):
    __slots__ = ("thread",)
    THREAD_FIELD_NUMBER: _ClassVar[int]
    thread: str
    def __init__(self, thread: _Optional[str] = ...) -> None: ...

class FollowResponse(_message.Message):
    __slots__ = ("header", "thread", "channel", "following", "reason")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    THREAD_FIELD_NUMBER: _ClassVar[int]
    CHANNEL_FIELD_NUMBER: _ClassVar[int]
    FOLLOWING_FIELD_NUMBER: _ClassVar[int]
    REASON_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    thread: str
    channel: str
    following: bool
    reason: str
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., thread: _Optional[str] = ..., channel: _Optional[str] = ..., following: bool = ..., reason: _Optional[str] = ...) -> None: ...

class UnfollowRequest(_message.Message):
    __slots__ = ("thread",)
    THREAD_FIELD_NUMBER: _ClassVar[int]
    thread: str
    def __init__(self, thread: _Optional[str] = ...) -> None: ...

class UnfollowResponse(_message.Message):
    __slots__ = ("header", "thread", "channel", "following")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    THREAD_FIELD_NUMBER: _ClassVar[int]
    CHANNEL_FIELD_NUMBER: _ClassVar[int]
    FOLLOWING_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    thread: str
    channel: str
    following: bool
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., thread: _Optional[str] = ..., channel: _Optional[str] = ..., following: bool = ...) -> None: ...

class ListGrantsRequest(_message.Message):
    __slots__ = ("principal",)
    PRINCIPAL_FIELD_NUMBER: _ClassVar[int]
    principal: str
    def __init__(self, principal: _Optional[str] = ...) -> None: ...

class ListGrantsResponse(_message.Message):
    __slots__ = ("header", "grants")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    GRANTS_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    grants: _containers.RepeatedCompositeFieldContainer[_types_pb2.Grant]
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., grants: _Optional[_Iterable[_Union[_types_pb2.Grant, _Mapping]]] = ...) -> None: ...

class PutGrantRequest(_message.Message):
    __slots__ = ("grant", "idempotency_key")
    GRANT_FIELD_NUMBER: _ClassVar[int]
    IDEMPOTENCY_KEY_FIELD_NUMBER: _ClassVar[int]
    grant: _types_pb2.Grant
    idempotency_key: str
    def __init__(self, grant: _Optional[_Union[_types_pb2.Grant, _Mapping]] = ..., idempotency_key: _Optional[str] = ...) -> None: ...

class PutGrantResponse(_message.Message):
    __slots__ = ("header", "grant")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    GRANT_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    grant: _types_pb2.Grant
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., grant: _Optional[_Union[_types_pb2.Grant, _Mapping]] = ...) -> None: ...

class DeleteGrantRequest(_message.Message):
    __slots__ = ("grant",)
    GRANT_FIELD_NUMBER: _ClassVar[int]
    grant: str
    def __init__(self, grant: _Optional[str] = ...) -> None: ...

class DeleteGrantResponse(_message.Message):
    __slots__ = ("header",)
    HEADER_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ...) -> None: ...

class DeleteBoardRequest(_message.Message):
    __slots__ = ("board",)
    BOARD_FIELD_NUMBER: _ClassVar[int]
    board: str
    def __init__(self, board: _Optional[str] = ...) -> None: ...

class DeleteBoardResponse(_message.Message):
    __slots__ = ("header", "deleted")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    DELETED_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    deleted: bool
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., deleted: bool = ...) -> None: ...

class ExplainGrantRequest(_message.Message):
    __slots__ = ("principal", "profile", "channel", "verb")
    PRINCIPAL_FIELD_NUMBER: _ClassVar[int]
    PROFILE_FIELD_NUMBER: _ClassVar[int]
    CHANNEL_FIELD_NUMBER: _ClassVar[int]
    VERB_FIELD_NUMBER: _ClassVar[int]
    principal: str
    profile: str
    channel: str
    verb: str
    def __init__(self, principal: _Optional[str] = ..., profile: _Optional[str] = ..., channel: _Optional[str] = ..., verb: _Optional[str] = ...) -> None: ...

class ExplainGrantResponse(_message.Message):
    __slots__ = ("header", "allowed", "decided_by", "grant")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    ALLOWED_FIELD_NUMBER: _ClassVar[int]
    DECIDED_BY_FIELD_NUMBER: _ClassVar[int]
    GRANT_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    allowed: bool
    decided_by: str
    grant: _types_pb2.Grant
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., allowed: bool = ..., decided_by: _Optional[str] = ..., grant: _Optional[_Union[_types_pb2.Grant, _Mapping]] = ...) -> None: ...

class EventsRequest(_message.Message):
    __slots__ = ("cursor", "filter", "progress_ms", "buffer")
    CURSOR_FIELD_NUMBER: _ClassVar[int]
    FILTER_FIELD_NUMBER: _ClassVar[int]
    PROGRESS_MS_FIELD_NUMBER: _ClassVar[int]
    BUFFER_FIELD_NUMBER: _ClassVar[int]
    cursor: str
    filter: _events_pb2.EventFilter
    progress_ms: int
    buffer: int
    def __init__(self, cursor: _Optional[str] = ..., filter: _Optional[_Union[_events_pb2.EventFilter, _Mapping]] = ..., progress_ms: _Optional[int] = ..., buffer: _Optional[int] = ...) -> None: ...

class EventsResponse(_message.Message):
    __slots__ = ("started", "event", "progress", "gap")
    STARTED_FIELD_NUMBER: _ClassVar[int]
    EVENT_FIELD_NUMBER: _ClassVar[int]
    PROGRESS_FIELD_NUMBER: _ClassVar[int]
    GAP_FIELD_NUMBER: _ClassVar[int]
    started: _events_pb2.EventsStarted
    event: _events_pb2.Event
    progress: _events_pb2.EventsProgress
    gap: _events_pb2.EventsGap
    def __init__(self, started: _Optional[_Union[_events_pb2.EventsStarted, _Mapping]] = ..., event: _Optional[_Union[_events_pb2.Event, _Mapping]] = ..., progress: _Optional[_Union[_events_pb2.EventsProgress, _Mapping]] = ..., gap: _Optional[_Union[_events_pb2.EventsGap, _Mapping]] = ...) -> None: ...

class WaitRequest(_message.Message):
    __slots__ = ("cursor", "filter", "timeout_ms", "limit")
    CURSOR_FIELD_NUMBER: _ClassVar[int]
    FILTER_FIELD_NUMBER: _ClassVar[int]
    TIMEOUT_MS_FIELD_NUMBER: _ClassVar[int]
    LIMIT_FIELD_NUMBER: _ClassVar[int]
    cursor: str
    filter: _events_pb2.EventFilter
    timeout_ms: int
    limit: int
    def __init__(self, cursor: _Optional[str] = ..., filter: _Optional[_Union[_events_pb2.EventFilter, _Mapping]] = ..., timeout_ms: _Optional[int] = ..., limit: _Optional[int] = ...) -> None: ...

class WaitResponse(_message.Message):
    __slots__ = ("header", "events", "cursor", "timed_out")
    HEADER_FIELD_NUMBER: _ClassVar[int]
    EVENTS_FIELD_NUMBER: _ClassVar[int]
    CURSOR_FIELD_NUMBER: _ClassVar[int]
    TIMED_OUT_FIELD_NUMBER: _ClassVar[int]
    header: ResponseHeader
    events: _containers.RepeatedCompositeFieldContainer[_events_pb2.Event]
    cursor: str
    timed_out: bool
    def __init__(self, header: _Optional[_Union[ResponseHeader, _Mapping]] = ..., events: _Optional[_Iterable[_Union[_events_pb2.Event, _Mapping]]] = ..., cursor: _Optional[str] = ..., timed_out: bool = ...) -> None: ...
