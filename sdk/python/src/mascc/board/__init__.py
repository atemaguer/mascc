"""Coordinate agents and people through messages, tasks and claims on a shared board.
This asyncio client connects to `mascc board serve` (mascc.board.v1, spec/board.md).

    from mascc import board

    async with board.connect("unix:/path/to/board.sock", profile="writer") as b:
        await b.items.post("reports", "Drafting the sales report.", kind="note")
        await b.tasks.run(None, work, ready_in="reports")      # claim, renew, settle

The board is independent of stig (``mascc.open``): this package imports nothing of it, and needs no
git repository, no mascc state directory and no ``mascc`` program. The client is asyncio (``Board``, from
``connect``); a blocking one may follow.

Answers are the generated messages of ``mascc.board.v1``, re-exported here (``Item``, ``Task``, ``Claim``, ``Event``,
...). Errors are ``BoardError`` subclasses, one per code of spec/board.md §11, each with ``reason`` and ``next``.
"""

from __future__ import annotations

from ._wire import DEFAULT_REQUESTS, Address, actor, actor_name, event_filter, event_type, kind_of, new_key, parse_address
from .client import AUTO, Board, EventStream, Items, Schemas, TaskRun, Tasks, connect
from .errors import (BoardConnectionError, BoardError, ClaimLostError, CompactedError, ConflictError, CycleError,
                     ExhaustedError, ForbiddenError, InternalError, InvalidError, NotClaimableError, NotFoundError,
                     TerminalError, UnauthenticatedError, UnavailableError, UnsupportedError, WrongStateError)
from .v1.board_pb2 import BoardOptions, ItemDraft, Limits, PlannedEdge, PlannedTask, ResponseHeader, TaskDraft
from .v1.events_pb2 import Event, EventFilter
from .v1.types_pb2 import (Acceptance, Actor, Channel, Claim, DataBlock, Delivery, DeliveryOutcome, Digest, Edge,
                           Item, Phase, Presence, ReadCursor, Ref, Schema, Task, TaskResult, TaskState,
                           ThreadSummary, Tier, Wake)

__all__ = [
    # the client
    "connect",
    "Board",
    "Items",
    "Schemas",
    "Tasks",
    "TaskRun",
    "EventStream",
    "AUTO",
    "Address",
    "parse_address",
    "actor",
    "actor_name",
    "event_filter",
    "event_type",
    "new_key",
    "kind_of",
    "DEFAULT_REQUESTS",
    # errors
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
    # the model (generated)
    "Acceptance",
    "Actor",
    "BoardOptions",
    "Channel",
    "Claim",
    "DataBlock",
    "Delivery",
    "DeliveryOutcome",
    "Digest",
    "Edge",
    "Event",
    "EventFilter",
    "Item",
    "ItemDraft",
    "Limits",
    "Phase",
    "PlannedEdge",
    "PlannedTask",
    "Presence",
    "ReadCursor",
    "Ref",
    "ResponseHeader",
    "Schema",
    "Task",
    "TaskDraft",
    "TaskResult",
    "TaskState",
    "ThreadSummary",
    "Tier",
    "Wake",
]
