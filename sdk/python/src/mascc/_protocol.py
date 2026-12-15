"""The gRPC service of `mascc serve` (mascc.v1, spec/grpc.md) without I/O: the requests, the answers as the SDK's
types, the errors, and which calls are sent again after a dropped connection. Shared by the sync and asyncio clients.

The SDK's types (``types.py``) read the camelCase JSON of the primitives. An answer is turned into that JSON by
``to_json`` (the proto3 JSON names, 64-bit integers as ints), and the few places where mascc.v1's shape differs from
it are put back (spec/grpc.md, "JSON names"): line ranges are ``[start, end]``, unions are flat with ``kind`` or
``result``, enums are the strings (``would-land``, ``not_clean``, ``active``), ``ObserveResponse.txnId`` is ``txn``.
"""

from __future__ import annotations

import os
from typing import cast
from .state import WorkState
from typing import Any, Dict, List, Mapping, Optional, Sequence, Tuple, Union

from google.protobuf import json_format, struct_pb2
from google.protobuf.descriptor import FieldDescriptor
from google.protobuf.message import DecodeError, Message

from .errors import ErrorCode, MasccError, error_from_wire
from .types import WarningFilter
from .types import (
    AbortResult,
    Finding,
    Hello,
    HookResult,
    LandResult,
    Lease,
    LeaseGrant,
    LeaseKeepalive,
    LeaseRevoke,
    ObserveResult,
    Observation,
    PolicyReload,
    PrepareResult,
    ReadObservation,
    SearchObservation,
    ServerStatus,
    SyncResult,
    TxnHandle,
    UncommittedRead,
    Warnings,
    WatchEvent,
    Workspace,
    WriteObservation,
    is_workspace_id,
    sync_result_from_json,
)
from .v1 import error_pb2, mascc_pb2, txn_pb2, watch_pb2

from ._version import VERSION
CLIENT = f"mascc-python/{VERSION}"
READ_UNCOMMITTED = "read-uncommitted"
OPTIONS_METADATA = "mascc-options-bin"
ERROR_TYPE_URL = "type.googleapis.com/mascc.v1.MasccError"
STATUS_DETAILS = "grpc-status-details-bin"

# The calls sent once more when the connection drops after the call was sent (its answer lost): those that only
# look, LeaseKeepAlive and RegisterWorkspace (doing it twice is doing it once), and Commit (a work lands once: a landing
# asked for again answers the one done, `already_landed`, spec/sdk.md "Landing work twice"). Any other (observe, read:
# it records a dirty read, sync, prepare, abort, lease_grant, lease_revoke) raises a `connection` error: the server may
# have done it. A call that was never sent (no server answered the connection) is sent again whatever it is. The same
# set as the TypeScript SDK's.
RETRIED_OPS = frozenset(
    ["open", "begin", "invalidations", "validate", "lease", "watch", "status", "revision", "lease_keepalive",
     "register_workspace", "list_workspaces", "state", "commit"]
)

Json = Dict[str, Any]
PathLike = Union[str, "os.PathLike[str]"]
WorkspaceRef = Union[Workspace, str, "os.PathLike[str]"]
"""Which workspace: a ``Workspace``, its id (``ws-`` and 16 hexadecimal digits), or a path to any directory inside a
workspace of kind ``git-worktree`` (any other ``str``, or an ``os.PathLike``)."""
GIT_KIND = "git-worktree"
#: A clone of the repository's shared remote (its locator: its directory).
CLONE_KIND = "clone"


# ---------------------------------------------------------------- messages to JSON


def _scalar(f: Any, v: Any) -> Any:
    if f.type == FieldDescriptor.TYPE_ENUM:
        ev = f.enum_type.values_by_number.get(v)
        return ev.name if ev is not None else v
    if f.type == FieldDescriptor.TYPE_MESSAGE:
        return to_json(v)
    return v


def to_json(msg: Message) -> Any:
    """A message as the JSON the SDK's types read: the proto3 JSON names; a field with presence only when set;
    other fields always (their defaults included); 64-bit integers as ints; ``LineRange`` as ``[start, end]``;
    ``Struct`` and ``Value`` as their JSON. Enums are their proto names (``enum_value`` turns them into strings)."""
    full = msg.DESCRIPTOR.full_name
    if full in ("google.protobuf.Struct", "google.protobuf.Value", "google.protobuf.ListValue"):
        return json_format.MessageToDict(msg)
    if full == "mascc.v1.LineRange":
        return [int(msg.start), int(msg.end)]  # type: ignore[attr-defined]
    out: Json = {}
    for f in msg.DESCRIPTOR.fields:
        if f.is_repeated:
            out[f.json_name] = [_scalar(f, x) for x in getattr(msg, f.name)]
        elif f.has_presence:
            if msg.HasField(f.name):
                out[f.json_name] = _scalar(f, getattr(msg, f.name))
        else:
            out[f.json_name] = _scalar(f, getattr(msg, f.name))
    return out


def enum_value(name: Any, prefix: str, sep: str = "_") -> Any:
    """``LAND_OUTCOME_WOULD_LAND`` -> ``would-land`` (prefix ``LAND_OUTCOME_``, sep ``-``); UNSPECIFIED -> None."""
    if not isinstance(name, str) or not name.startswith(prefix):
        return name
    rest = name[len(prefix):]
    if rest == "UNSPECIFIED":
        return None
    return rest.lower().replace("_", sep)


def _drop_empty(d: Json, *keys: str) -> Json:
    """The optional lists the SDK's types leave out when empty (an empty repeated field in mascc.v1): left out."""
    for k in keys:
        if d.get(k) == []:
            del d[k]
    return d


def finding_json(d: Json) -> Json:
    other = d.get("other")
    if isinstance(other, dict):
        _drop_empty(other, "commits")
    return _drop_empty(d, "symbols", "callers", "diff")


def sync_json(d: Json) -> Json:
    """``{"merged": {...}}`` / ``{"skipped": {...}}`` -> the flat ``{"result": "merged", ...}``."""
    if "merged" in d:
        m = dict(d["merged"])
        for a in m.get("adapt") or []:
            _drop_empty(a, "callers")
        return {"result": "merged", **m}
    s = dict(d.get("skipped") or {})
    s["reason"] = enum_value(s.get("reason"), "SYNC_SKIP_REASON_")
    return {"result": "skipped", **s}


def land_json(d: Json) -> Json:
    d = dict(d)
    d["result"] = enum_value(d.get("result"), "LAND_OUTCOME_", "-")
    d["blocking"] = [finding_json(f) for f in d.get("blocking") or []]
    return d


def lease_json(d: Json) -> Json:
    return {**d, "state": enum_value(d.get("state"), "LEASE_STATE_")}


def error_json(e: error_pb2.MasccError) -> Json:
    return to_json(e)  # type: ignore[no-any-return]


# ---------------------------------------------------------------- errors


def error_of(e: Any) -> Optional[MasccError]:
    """The mascc error of a failed call (the ``MasccError`` in its status details), or None when the status has no
    such detail: it came from the transport (no server, a connection lost)."""
    try:
        trailers = e.trailing_metadata() or ()
    except Exception:
        return None
    from google.rpc import status_pb2  # type: ignore[import-untyped]

    for k, v in trailers:
        if k != STATUS_DETAILS or not isinstance(v, bytes):
            continue
        try:
            st = status_pb2.Status.FromString(v)
        except DecodeError:
            return None
        for a in st.details:
            if a.type_url == ERROR_TYPE_URL:
                me = error_pb2.MasccError()
                a.Unpack(me)
                return error_from_wire(error_json(me))
    return None


# The transport's words for "no connection was made", so the request never reached a server (grpc core, macOS and
# Linux).
_NOT_CONNECTED = (
    "failed to connect",
    "connection refused",
    "no such file",
    "connections to all backends failing",
    "connect failed",
    "dns resolution failed",
    "no connection established",
)


def not_sent(e: Any) -> bool:
    """A transport failure (``error_of`` is None) of a call that never reached a server: UNAVAILABLE while making
    the connection."""
    import grpc

    try:
        code = e.code()
        details = str(e.details() or "").lower()
    except Exception:
        return False
    return code == grpc.StatusCode.UNAVAILABLE and any(w in details for w in _NOT_CONNECTED)


def transport_message(e: Any) -> str:
    try:
        return f"{e.code().name}: {e.details()}"
    except Exception:
        return repr(e)


# ---------------------------------------------------------------- the connection's options


def options_message(repo: Optional[str], policy: Optional[Mapping[str, Any]], policy_files: bool) -> mascc_pb2.ConnectionOptions:
    o = mascc_pb2.ConnectionOptions(policy_files=policy_files, client=CLIENT)
    if repo is not None:
        o.repo = repo
    if policy is not None:
        if not isinstance(policy, Mapping):
            raise TypeError("policy is a JSON object (a dict)")
        s = struct_pb2.Struct()
        json_format.ParseDict(dict(policy), s)
        o.policy.CopyFrom(s)
    return o


def options_metadata(o: mascc_pb2.ConnectionOptions) -> Tuple[Tuple[str, bytes], ...]:
    return ((OPTIONS_METADATA, o.SerializeToString()),)


def decode_open(r: mascc_pb2.OpenResponse) -> Hello:
    return Hello.from_json(
        {"server": r.server, "store": r.store, "pid": int(r.pid), "revision": int(r.header.revision), "version": r.version or None}
    )


# ---------------------------------------------------------------- transactions


def handle_message(h: TxnHandle, txn_id: Optional[int] = None) -> txn_pb2.TxnHandle:
    """How a request names its transaction: the handle's fields (valid on any connection, after any restart).
    ``id`` is informative (the newest id seen): the server resolves the workspace's open transaction itself."""
    m = txn_pb2.TxnHandle(workspace_id=h.workspace_id, session=h.session)
    i = txn_id if txn_id is not None else h.id
    if i is not None:
        m.id = i
    if h.agent is not None:
        m.agent = h.agent
    if h.task is not None:
        m.task = h.task
    return m


def begin_request(workspace: WorkspaceRef, agent: Optional[str], task: Optional[str], session: Optional[str], owner: Optional[str] = None) -> mascc_pb2.BeginRequest:
    """A ``Workspace`` or a workspace id is sent as ``workspace_id``; a path (made absolute) as ``locate``, of kind
    ``git-worktree``."""
    if isinstance(workspace, Workspace):
        r = mascc_pb2.BeginRequest(workspace_id=workspace.id)
    elif isinstance(workspace, str) and is_workspace_id(workspace):
        r = mascc_pb2.BeginRequest(workspace_id=workspace)
    elif isinstance(workspace, (str, os.PathLike)):
        r = mascc_pb2.BeginRequest(locate=mascc_pb2.WorkspaceLocator(kind=GIT_KIND, locator=os.path.abspath(os.fspath(workspace))))
    else:
        raise TypeError(f"begin: a workspace is a Workspace, a workspace id or a path, not {type(workspace).__name__}")
    if agent is not None:
        r.agent = agent
    if task is not None:
        r.task = task
    if session is not None:
        r.session = session
    if owner is not None:
        r.owner = owner
    return r


def decode_begin(r: mascc_pb2.BeginResponse) -> TxnHandle:
    if not r.HasField("txn"):
        raise MasccError(ErrorCode.INTERNAL, "mascc serve: Begin answered no handle")
    return TxnHandle.from_json(to_json(r.txn))


def register_workspace_request(kind: str, locator: str, owner: Optional[str]) -> mascc_pb2.RegisterWorkspaceRequest:
    """A ``git-worktree`` or ``clone`` locator is a path: made absolute. Other kinds' locators are sent as they are."""
    if kind in (GIT_KIND, CLONE_KIND):
        locator = os.path.abspath(os.fspath(locator))
    r = mascc_pb2.RegisterWorkspaceRequest(workspace=mascc_pb2.WorkspaceLocator(kind=kind, locator=locator))
    if owner is not None:
        r.owner = owner
    return r


def decode_workspace(r: txn_pb2.Workspace) -> Workspace:
    return Workspace.from_json(to_json(r))


def list_workspaces_request(kind: Optional[str]) -> mascc_pb2.ListWorkspacesRequest:
    r = mascc_pb2.ListWorkspacesRequest()
    if kind is not None:
        r.kind = kind
    return r


def decode_list_workspaces(r: mascc_pb2.ListWorkspacesResponse) -> List[Workspace]:
    return [decode_workspace(w) for w in r.workspaces]


def observation_json(o: Union[Observation, Mapping[str, Any]]) -> Json:
    if isinstance(o, (ReadObservation, WriteObservation, SearchObservation)):
        return o.to_json()
    if isinstance(o, Mapping) and o.get("kind") in ("read", "write", "search"):
        return dict(o)
    raise TypeError("observe takes a ReadObservation, WriteObservation or SearchObservation (or its JSON, with `kind`)")


def _range(v: Any) -> Json:
    return {"start": int(v[0]), "end": int(v[1])}


def observation_message(o: Union[Observation, Mapping[str, Any]]) -> txn_pb2.Observation:
    """An observation (the SDK's JSON form: ``kind``, ``before: null`` for a created file, ``[start, end]``) as an
    ``Observation``."""
    d = observation_json(o)
    kind = d.pop("kind")
    body: Json = {}
    for k, v in d.items():
        if k in ("lines", "oldLines") and v is not None:
            body[k] = _range(v)
        elif kind == "write" and k == "before" and v is None:
            body["created"] = True
        elif kind == "write" and k == "after" and v is None:
            body["deleted"] = True
        elif v is not None:
            body[k] = v
    msg = txn_pb2.Observation()
    json_format.ParseDict({kind: body}, msg)
    return msg


def decode_observe(r: mascc_pb2.ObserveResponse) -> Tuple[ObserveResult, Optional[MasccError]]:
    """The result, and the automatic sync's error (``syncError``: it failed after the observation was recorded)."""
    d: Json = {}
    if r.HasField("txn_id"):
        d["txn"] = int(r.txn_id)
    if r.HasField("sync"):
        d["sync"] = sync_json(to_json(r.sync))
    err = error_from_wire(error_json(r.sync_error)) if r.HasField("sync_error") else None
    return ObserveResult.from_json(d), err


def decode_invalidations(r: mascc_pb2.InvalidationsResponse) -> Warnings:
    d = to_json(r)
    d.pop("header", None)
    return Warnings.from_json(d)


def read_request(h: TxnHandle, target: str, isolation: str) -> mascc_pb2.ReadRequest:
    return mascc_pb2.ReadRequest(txn=handle_message(h), target=target, isolation=isolation)


def decode_read(r: mascc_pb2.ReadResponse) -> UncommittedRead:
    d = to_json(r)
    d.pop("header", None)
    return UncommittedRead.from_json(d)


def decode_sync(r: mascc_pb2.SyncResponse) -> SyncResult:
    return sync_result_from_json(sync_json(to_json(r.result)))


def validate_request(h: TxnHandle, target: Optional[str], live: bool) -> mascc_pb2.ValidateRequest:
    r = mascc_pb2.ValidateRequest(txn=handle_message(h), live=live)
    if target is not None:
        r.target = target
    return r


def decode_validate(r: mascc_pb2.ValidateResponse) -> List[Finding]:
    return [Finding.from_json(finding_json(to_json(f))) for f in r.findings]


def expect_json(expect: Optional[Mapping[str, Any]]) -> Optional[Json]:
    """``expect`` as the wire spells it; takes ``target_tip`` or ``targetTip``, and ``revision``."""
    if expect is None:
        return None
    out: Json = {}
    tip = expect.get("target_tip", expect.get("targetTip"))
    if tip is not None:
        out["targetTip"] = tip
    if expect.get("revision") is not None:
        out["revision"] = expect["revision"]
    unknown = set(expect) - {"target_tip", "targetTip", "revision"}
    if unknown:
        raise TypeError(f"expect takes target_tip and revision, not {sorted(unknown)}")
    return out


def commit_fields(
    target: Optional[str],
    force: bool,
    dry_run: bool,
    accept: Optional[Sequence[str]],
    max_attempts: Optional[int],
    no_defer: bool,
    expect: Optional[Mapping[str, Any]],
) -> Json:
    """The fields of a ``CommitRequest`` besides ``txn``, in its JSON form."""
    f: Json = {}
    if target is not None:
        f["target"] = target
    if force:
        f["force"] = True
    if dry_run:
        f["dryRun"] = True
    if accept:
        f["accept"] = list(accept)
    if max_attempts is not None:
        f["maxAttempts"] = max_attempts
    if no_defer:
        f["noDefer"] = True
    e = expect_json(expect)
    if e is not None:
        f["expect"] = e
    return f


def commit_request(h: TxnHandle, fields: Json) -> mascc_pb2.CommitRequest:
    r = mascc_pb2.CommitRequest()
    json_format.ParseDict(fields, r)
    r.txn.CopyFrom(handle_message(h))
    return r


def decode_commit(r: mascc_pb2.CommitResponse) -> LandResult:
    return LandResult.from_json(land_json(to_json(r.result)))


def prepare_request(h: TxnHandle, target: Optional[str]) -> mascc_pb2.PrepareRequest:
    r = mascc_pb2.PrepareRequest(txn=handle_message(h))
    if target is not None:
        r.target = target
    return r


def decode_prepare(r: mascc_pb2.PrepareResponse) -> PrepareResult:
    # The answer's revision is part of the result: commit(expect={target_tip: base, revision}) uses it.
    d = to_json(r)
    d.pop("header", None)
    d["blocking"] = [finding_json(f) for f in d.get("blocking") or []]
    d["findings"] = [finding_json(f) for f in d.get("findings") or []]
    d.setdefault("base", None)
    d["revision"] = int(r.header.revision)
    return PrepareResult.from_json(d)


def abort_request(h: TxnHandle, reason: Optional[str], redo: bool) -> mascc_pb2.AbortRequest:
    r = mascc_pb2.AbortRequest(txn=handle_message(h), redo=redo)
    if reason is not None:
        r.reason = reason
    return r


def decode_abort(r: mascc_pb2.AbortResponse) -> AbortResult:
    d = to_json(r)
    d.pop("header", None)
    return AbortResult.from_json(d)


def decode_lease(r: mascc_pb2.TxnLeaseResponse) -> Optional[Lease]:
    return Lease.from_json(lease_json(to_json(r.lease))) if r.HasField("lease") else None


# ---------------------------------------------------------------- the server's calls


def _own(r: Message) -> Json:
    d = to_json(r)
    d.pop("header", None)
    return d  # type: ignore[no-any-return]


def lease_grant_request(session: str, ttl: Optional[float]) -> mascc_pb2.LeaseGrantRequest:
    r = mascc_pb2.LeaseGrantRequest(session=session)
    if ttl is not None:
        r.ttl = ttl
    return r


def decode_lease_grant(r: mascc_pb2.LeaseGrantResponse) -> LeaseGrant:
    return LeaseGrant.from_json(_own(r))


def decode_lease_keepalive(r: mascc_pb2.LeaseKeepAliveResponse) -> LeaseKeepalive:
    return LeaseKeepalive.from_json(_own(r))


def decode_lease_revoke(r: mascc_pb2.LeaseRevokeResponse) -> LeaseRevoke:
    return LeaseRevoke.from_json(_own(r))


def decode_status(r: mascc_pb2.StatusResponse) -> ServerStatus:
    return ServerStatus.from_json(_own(r))


def decode_reload_policy(r: mascc_pb2.ReloadPolicyResponse) -> PolicyReload:
    d = to_json(r)
    d.pop("header", None)
    for k in ("policy", "before", "after"):
        d[k] = d.get(k) or {}
    d["revision"] = int(r.header.revision)
    return PolicyReload.from_json(d)


def whole_numbers(v: Any) -> Any:
    """A ``Struct``'s JSON with its whole numbers as ints: protobuf's ``Struct`` holds every number as a double, and
    mascc's JSON (``mascc state --json``) writes counts, ids and times as integers."""
    if isinstance(v, float) and v.is_integer():
        return int(v)
    if isinstance(v, dict):
        return {k: whole_numbers(x) for k, x in v.items()}
    if isinstance(v, list):
        return [whole_numbers(x) for x in v]
    return v


def state_request(work: Optional[str], level: Optional[str], as_user: Optional[str]) -> mascc_pb2.StateRequest:
    r = mascc_pb2.StateRequest()
    for name, v in (("work", work), ("level", level), ("as_user", as_user)):
        if v is not None:
            setattr(r, name, v)
    return r


def decode_state(r: mascc_pb2.StateResponse) -> List[WorkState]:
    """The ``State`` answer: one JSON object per work, as ``mascc state --json`` prints it."""
    return [cast(WorkState, whole_numbers(json_format.MessageToDict(s))) for s in r.states]


# ---------------------------------------------------------------- watch


def warning_filter(f: Optional[WarningFilter]) -> Optional[mascc_pb2.WarningFilter]:
    if f is None or not (f.paths or f.names or f.kinds):
        return None
    return mascc_pb2.WarningFilter(paths=list(f.paths), names=list(f.names), kinds=list(f.kinds))


def invalidations_request(
    h: Any, f: Optional[WarningFilter] = None, digest: bool = False, silent: bool = False
) -> mascc_pb2.InvalidationsRequest:
    r = mascc_pb2.InvalidationsRequest(txn=h, digest=digest, silent=silent)
    wf = warning_filter(f)
    if wf is not None:
        r.filter.CopyFrom(wf)
    return r


def watch_request(from_revision: Optional[int], f: Optional[WarningFilter] = None) -> mascc_pb2.WatchRequest:
    r = mascc_pb2.WatchRequest()
    if from_revision is not None:
        r.from_revision = from_revision
    wf = warning_filter(f)
    if wf is not None:
        r.filter.CopyFrom(wf)
    return r


def watch_event_json(ev: watch_pb2.WatchEvent, watch_id: Optional[str]) -> Json:
    """A ``WatchEvent`` in the SDK's flat shape: the body's fields beside ``event`` (``invalidate``'s
    ``sourceTxn`` as ``source: {"txn": ...}``)."""
    d = to_json(ev)
    for body in ("invalidate", "land", "sync", "lease"):
        b = d.pop(body, None)
        if isinstance(b, dict):
            st = b.pop("sourceTxn", None)
            if st is not None:
                b["source"] = {"txn": st}
            for k, v in b.items():
                d.setdefault(k, v)
    if watch_id is not None:
        d["watch"] = watch_id
    return d  # type: ignore[no-any-return]


def compacted_event(compact_revision: int, revision: int, watch_id: Optional[str]) -> Json:
    d: Json = {"event": "compacted", "revision": revision, "compactRevision": compact_revision}
    if watch_id is not None:
        d["watch"] = watch_id
    return d


def decode_watch_event(d: Json) -> WatchEvent:
    return WatchEvent.from_json(d)


# ---------------------------------------------------------------- watch events


def is_for(ev: WatchEvent, h: TxnHandle, txn_id: Optional[int]) -> bool:
    """Is this ``invalidate`` event for this transaction: its id, or its session (or a subagent's of it)."""
    if ev.txn is not None and txn_id is not None and ev.txn == txn_id:
        return True
    s = ev.session
    return s is not None and (s == h.session or s.startswith(h.session + "/"))


def hook_request(payload: Any, *, agent: Optional[str], owner: Optional[str], task: Optional[str], workspace: Optional[str], sync: Optional[str], harness: Optional[str], cwd: Optional[str]) -> mascc_pb2.HookRequest:
    """A harness's hook payload for the server's ``Hook`` call: its identity in ``identity`` (no environment digest:
    the event runs in the server's environment with these labels)."""
    import json as _json

    identity = {k: v for k, v in (("MASCC_AGENT", agent), ("MASCC_OWNER", owner), ("MASCC_TASK", task), ("MASCC_WORKSPACE", workspace), ("MASCC_SYNC", sync)) if v}
    where = cwd or (payload.get("cwd") if isinstance(payload, dict) and isinstance(payload.get("cwd"), str) else None) or os.getcwd()
    return mascc_pb2.HookRequest(
        args=["--agent", harness or "claude-code"],
        input=_json.dumps(payload),
        cwd=os.path.abspath(where),
        env="",
        elapsed=0.0,
        identity=identity,
    )


def decode_hook(r: mascc_pb2.HookResponse) -> HookResult:
    import json as _json

    output: Optional[Dict[str, Any]] = None
    text = r.stdout.strip()
    if text:
        try:
            v = _json.loads(text)
            output = v if isinstance(v, dict) else None
        except ValueError:
            output = None
    return HookResult(exit=int(r.exit), stdout=r.stdout, stderr=r.stderr, output=output)
