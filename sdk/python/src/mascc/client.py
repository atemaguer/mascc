"""The synchronous API: ``open()``, ``Mascc``, ``Transaction``. Thread-safe.

A client of the gRPC service of `mascc serve` (mascc.v1, spec/grpc.md), on one gRPC channel to the server's Unix
socket at a time. Every call carries the connection's options (the ``mascc-options-bin`` metadata), so nothing
about a connection lives in the server: after a reconnection, calls are sent as they were. A watch (while a
listener exists) is a server stream read by its own thread; its events go to a dispatcher thread, which calls the
listeners (``on_invalidate``, ``on_event``). A supervisor thread keeps the sessions' leases alive and reconnects
when the connection drops.
"""

from __future__ import annotations

import itertools
import os
import queue
import sys
import threading
import time
from dataclasses import dataclass
from typing import Any, Callable, Dict, List, Mapping, Optional, Sequence, Tuple, Union

import grpc

from . import _protocol as P
from .state import WorkState
from ._discovery import Address, Command, Location, Remote, Spawned, address_of, clone_state, joined_at, locate, mascc_command, no_server, remote_of, spawn_server
from ._events import EVENT_KINDS, EventStream, events_request
from ._format import format_warnings
from .errors import CompactedError, ErrorCode, MasccConnectionError, MasccError
from .types import (
    AbortResult,
    Finding,
    Hello,
    HookResult,
    WarningFilter,
    LandResult,
    Lease,
    LeaseGrant,
    LeaseKeepalive,
    LeaseRevoke,
    ObserveResult,
    Observation,
    PrepareResult,
    PolicyReload,
    ServerStatus,
    SyncResult,
    TxnHandle,
    UncommittedRead,
    Warning,
    Warnings,
    WatchEvent,
    Workspace,
    is_workspace_id,
)
from .v1 import mascc_pb2 as pb

__all__ = ["open", "Mascc", "Transaction", "Workspaces", "Options"]

PathLike = Union[str, "os.PathLike[str]"]
WorkspaceRef = P.WorkspaceRef
InvalidateFn = Callable[[Warning, "Transaction"], Any]
EventFn = Callable[[WatchEvent], Any]
ErrorFn = Callable[[BaseException], Any]

# The service's methods, by the SDK's names of the calls.
METHODS = {
    "open": "Open",
    "begin": "Begin",
    "observe": "Observe",
    "invalidations": "Invalidations",
    "read": "Read",
    "sync": "Sync",
    "validate": "Validate",
    "prepare": "Prepare",
    "commit": "Commit",
    "abort": "Abort",
    "lease": "TxnLease",
    "lease_grant": "LeaseGrant",
    "lease_keepalive": "LeaseKeepAlive",
    "lease_revoke": "LeaseRevoke",
    "status": "Status",
    "revision": "Revision",
    "register_workspace": "RegisterWorkspace",
    "list_workspaces": "ListWorkspaces",
    "publish": "Publish",
    "hook": "Hook",
    "reload_policy": "ReloadPolicy",
    "state": "State",
}

# No size limit on messages (a landing's check output, a file's text); a lost connection is tried again soon.
CHANNEL_OPTIONS = [
    ("grpc.max_receive_message_length", -1),
    ("grpc.max_send_message_length", -1),
    ("grpc.initial_reconnect_backoff_ms", 50),
    ("grpc.min_reconnect_backoff_ms", 50),
    ("grpc.max_reconnect_backoff_ms", 1000),
    # Each client its own connection: by default gRPC shares one connection between a process's channels to the
    # same target, and the server counts and tracks clients by their connection.
    ("grpc.use_local_subchannel_pool", 1),
]


def _closed() -> MasccError:
    return MasccError(ErrorCode.CLOSED, "this mascc instance is closed")


class _NotSent(MasccConnectionError):
    """No server answered the connection: the request never reached one, so it is safe to send it again."""


class _Lost(MasccConnectionError):
    """The connection was lost after the request was sent: the server may have done it."""


def stub_of(channel: Any) -> Any:
    from .v1 import mascc_pb2_grpc

    return mascc_pb2_grpc.MasccStub(channel)  # type: ignore[no-untyped-call]


def failure(c: Any, op: str, e: grpc.RpcError) -> MasccError:
    """The exception for a failed call: the server's ``MasccError``, or a connection error (and the connection
    marked lost)."""
    me = P.error_of(e)
    if me is not None:
        return me
    code = e.code() if hasattr(e, "code") else None
    if code == grpc.StatusCode.DEADLINE_EXCEEDED:
        return MasccConnectionError(f"mascc serve did not answer `{op}` in time")
    c.lost()
    if P.not_sent(e):
        return _NotSent(f"no mascc server answers ({P.transport_message(e)})")
    hint = ": it may have landed, and commit() again answers whether it did (already_landed)" if op == "commit" else ""
    return _Lost(f"the connection to mascc serve was lost during `{op}` ({P.transport_message(e)}){hint}")


@dataclass(frozen=True)
class Options:
    """The options of ``open`` (see there)."""

    policy: Optional[Mapping[str, Any]] = None
    policy_files: bool = True
    create: bool = True
    mascc: Command = None
    auto_start: bool = True
    lease_ttl: Optional[float] = 60.0
    start_timeout: float = 5.0
    hello_timeout: float = 2.0
    remote: Optional[Remote] = None
    signals: Optional[WarningFilter] = None


# ---------------------------------------------------------------- one connection


class _Connection:
    """A gRPC channel to the server and what its ``Open`` answered."""

    def __init__(self, address: Address, metadata: Tuple[Tuple[str, Any], ...], on_lost: Callable[["_Connection"], None]) -> None:
        if address.is_tcp:
            self.channel = grpc.secure_channel(address.target(), address.credentials(), options=CHANNEL_OPTIONS)
        else:
            self.channel = grpc.insecure_channel(address.target(), options=CHANNEL_OPTIONS)
        self.stub = stub_of(self.channel)
        self.metadata = metadata + address.metadata()
        self._on_lost = on_lost
        self._lock = threading.Lock()
        self.alive = True
        self.hello: Optional[Hello] = None
        self._ready = False
        self._subscribed = False

    def watch_state(self) -> None:
        """gRPC connects again by itself when the connection drops; this client wants to know (a new server is
        opened with Open, and the leases are kept alive on it at once), so a connection that was ready and is no
        longer is lost. Calls still running on it finish or fail on their own."""
        self._subscribed = True
        self.channel.subscribe(self._state, try_to_connect=False)

    def _state(self, state: grpc.ChannelConnectivity) -> None:
        if state == grpc.ChannelConnectivity.READY:
            self._ready = True
        elif self._ready and state != grpc.ChannelConnectivity.SHUTDOWN:
            self.lost(close=False)

    def call(self, op: str, req: Any, timeout: Optional[float] = None) -> Any:
        if not self.alive:
            raise _NotSent("the connection to mascc serve is closed")
        try:
            return getattr(self.stub, METHODS[op])(req, metadata=self.metadata, timeout=timeout)
        except grpc.RpcError as e:
            raise failure(self, op, e) from None

    def lost(self, close: bool = True) -> None:
        """No new call goes to this connection. ``close``: close the channel now (else in a few seconds, when the
        calls still running on it are done)."""
        with self._lock:
            if not self.alive:
                return
            self.alive = False
        self._on_lost(self)
        if close:
            self.close()
        else:
            t = threading.Timer(5.0, self.close)
            t.daemon = True
            t.start()

    def close(self) -> None:
        self.alive = False
        if not self._subscribed:
            self._close_channel()
            return
        # grpcio's thread that polls the state ends within 0.2 s of the last unsubscribe; closing the channel while
        # it polls makes it fail (an uncaught "Channel closed!" in that thread). So close a little later.
        self._subscribed = False
        try:
            self.channel.unsubscribe(self._state)
        except Exception:
            pass
        t = threading.Timer(0.5, self._close_channel)
        t.daemon = True
        t.start()

    def _close_channel(self) -> None:
        try:
            self.channel.close()
        except Exception:
            pass


class _Watch:
    __slots__ = ("call", "conn", "id")

    def __init__(self, call: Any, conn: _Connection) -> None:
        self.call = call
        self.conn = conn
        self.id: Optional[str] = None


# ---------------------------------------------------------------- open


def open(  # noqa: A001 - mascc.open is the SDK's open (spec/sdk.md)
    repo_dir: PathLike,
    *,
    policy: Optional[Mapping[str, Any]] = None,
    policy_files: bool = True,
    create: bool = True,
    mascc: Command = None,
    auto_start: bool = True,
    lease_ttl: Optional[float] = 60.0,
    start_timeout: float = 5.0,
    hello_timeout: float = 2.0,
    signals: Optional[WarningFilter] = None,
    server: Optional[str] = None,
    token: Optional[str] = None,
    ca: Optional[str] = None,
) -> "Mascc":
    """Open mascc for the git repository that contains ``repo_dir``, through its ``mascc serve``.

    - ``policy``: a policy object put on top of the policy files (or used alone with ``policy_files=False``); the
      server checks it when the connection opens (``PolicyError``).
    - ``create``: enable mascc for the repository if it is not yet (``mascc setup --no-hooks``); else ``not-enabled``.
    - ``mascc``: the mascc program (a path or an argument list). Default: ``MASCC_BIN``, else ``mascc`` on PATH.
    - ``auto_start``: when no server answers, start ``mascc serve --exit-with <this pid>`` in the repository and wait
      for it (at most ``start_timeout`` seconds). With ``False``, raise a ``connection`` error instead.
    - ``lease_ttl``: the TTL (seconds) of the server lease granted to each session that begins a transaction here,
      kept alive while this ``Mascc`` is open and revoked by ``close``. ``None``: grant none.
    - ``hello_timeout``: how long to wait for a server's answer to ``Open``.
    - ``signals``: a ``WarningFilter``: the server sends only the warnings that match (its ``invalidate`` events and
      ``invalidations``), by path glob, name and kind.
    - ``server``, ``token``, ``ca``: a coordinator on another machine (``<host>:<port>``, over TCP with TLS), the
      bearer token to send it, and the certificate (PEM file) its certificate must be signed by. Defaults:
      ``MASCC_SERVER``, ``MASCC_TOKEN``, ``MASCC_CA``, else what a clone joined with ``mascc workspace join`` names.
      With one, every call goes there, the store of this machine is not used, and no server is started.

    Errors: ``not-a-repository``, ``not-enabled``, ``PolicyError``, ``connection``."""
    remote = remote_of(os.fspath(repo_dir), server, token, ca)
    o = Options(
        policy=policy,
        policy_files=policy_files,
        create=create,
        mascc=mascc,
        auto_start=auto_start,
        lease_ttl=lease_ttl,
        start_timeout=start_timeout,
        hello_timeout=hello_timeout,
        remote=remote,
        signals=signals,
    )
    cmd = mascc_command(o.mascc)
    if remote is not None:
        loc = Location(repo=os.path.abspath(os.fspath(repo_dir)), state_dir="", socket="")
    else:
        loc = locate(cmd, os.fspath(repo_dir), o.create)
    m = Mascc(cmd, loc, o)
    try:
        m._ensure_conn()  # Open checks the options, the policy included
    except BaseException:
        m.close()
        raise
    return m


# ---------------------------------------------------------------- Mascc


class Mascc:
    """mascc for one repository, through its server (spec/sdk.md ``Mascc``). Use ``open()`` to make one; close it
    with ``close()`` or a ``with`` block."""

    def __init__(self, cmd: List[str], loc: Location, options: Options) -> None:
        self._cmd = cmd
        self._loc = loc
        self._o = options
        self._address = options.remote.address if options.remote is not None else address_of(loc)
        # Over TCP the repository is the server's: a directory of this machine means nothing there.
        self._options_msg = P.options_message(None if options.remote is not None else loc.repo, options.policy, options.policy_files)
        self._metadata = P.options_metadata(self._options_msg)
        self._closed = False
        self._conn: Optional[_Connection] = None
        self._conn_lock = threading.RLock()
        self._connected_once = False
        self._txns: List[Transaction] = []
        self._txns_lock = threading.Lock()
        self._listeners_lock = threading.Lock()
        self._next_listener = itertools.count(1)
        # The subscriptions events() gave out (closed with the Mascc), and those of on(<kind>), by handle.
        self._streams: "set[EventStream]" = set()
        self._on_streams: Dict[int, EventStream] = {}
        self._invalidate: Dict[int, InvalidateFn] = {}
        self._event: Dict[int, EventFn] = {}
        self._error: Dict[int, ErrorFn] = {}
        # The sessions' leases (session -> lease id), granted here, kept alive by the supervisor, revoked by close.
        self._leases: Dict[str, int] = {}
        self._leases_lock = threading.Lock()
        # The watch: wanted while a listener exists; resumed from the newest revision seen.
        self._watch_lock = threading.Lock()
        self._watch: Optional[_Watch] = None
        # The newest revision the watch has seen (None: never watched; then the first watch starts at the store's
        # revision when the server gets the request).
        self._cursor: Optional[int] = None
        self._events: "queue.Queue[Optional[Tuple[str, Any]]]" = queue.Queue()
        self._dispatcher = threading.Thread(target=self._dispatch_loop, name="mascc-events", daemon=True)
        self._dispatcher.start()
        self._wake = threading.Condition()
        self._kicked = False
        self._supervisor = threading.Thread(target=self._supervise, name="mascc-supervisor", daemon=True)
        self._supervisor.start()

    # ------------------------------------------------ public

    @property
    def state_dir(self) -> str:
        """The repository's state directory (the one that holds ``state.db`` and the server's sockets)."""
        return self._loc.state_dir

    @property
    def socket_path(self) -> str:
        """The server's gRPC socket (``grpc.sock``)."""
        return self._loc.socket

    @property
    def server(self) -> Optional[Hello]:
        """What the current server answered to ``Open`` (its ``pid``, ``store``, ``server`` name, ``version``)."""
        c = self._conn
        return c.hello if c is not None else None

    @property
    def workspaces(self) -> "Workspaces":
        """The workspaces mascc knows: ``register`` one, ``list`` them."""
        return Workspaces(self)

    def begin(self, workspace: WorkspaceRef, *, agent: Optional[str] = None, task: Optional[str] = None, session: Optional[str] = None, owner: Optional[str] = None) -> "Transaction":
        """Start, or continue, the transaction of one workspace. ``workspace`` is a ``Workspace``, a workspace id
        (``ws-`` and 16 hexadecimal digits), or a path to any directory inside a workspace of kind ``git-worktree``
        (any other ``str``, or an ``os.PathLike``; made absolute). Writes nothing to the store until the first observation. ``session``
        default: one per workspace. ``owner``: the person this session works for, as your harness names them (local
        mode; sessions of one owner in one workspace are one party, and other users' warnings name the owner). Grants the session a server lease (kept alive while this ``Mascc`` is open)
        unless ``lease_ttl=None``. Errors: ``closed``, ``not-a-workspace``."""
        clone: Optional[str] = None
        if self._address.is_tcp and not isinstance(workspace, Workspace) and not (isinstance(workspace, str) and is_workspace_id(workspace)):
            # The coordinator can't read this machine: the clone's own config names its workspace.
            j = joined_at(os.fspath(workspace))
            if j is None:
                raise MasccError(ErrorCode.NOT_A_WORKSPACE, f"{os.path.abspath(os.fspath(workspace))} is not a clone joined to a coordinator on another machine (mascc workspace join)")
            workspace, clone = j.workspace_id, j.root
        req = P.begin_request(workspace, agent, task, session, owner)
        h = P.decode_begin(self._call("begin", lambda: req))
        t = Transaction(self, h)
        t._clone = clone
        with self._txns_lock:
            self._txns.append(t)
        self._ensure_lease(h.session)
        if self._has_invalidate_listeners():
            self._events.put(("refresh", t))
        return t

    def on_invalidate(self, fn: InvalidateFn) -> int:
        """Call ``fn(warning, txn)`` with each new invalidation of a transaction begun here; it then counts as
        delivered. Pushed: the server's ``invalidate`` watch events start the delivery (no polling). ``fn`` runs on
        the dispatcher thread; it may call the SDK. Returns a handle for ``off``."""
        h = self._add(self._invalidate, fn)
        self._events.put(("refresh", None))  # what was queued before the listener
        return h

    def on_event(self, fn: EventFn) -> int:
        """Call ``fn(event)`` with every watch event of the store (``WatchEvent``: ``invalidate``, ``land``,
        ``sync``, ``abort``, ``lease_expired``, ...), in revision order. Returns a handle for ``off``."""
        return self._add(self._event, fn)

    def events(
        self,
        *,
        since: Optional[int] = None,
        kinds: Optional[Sequence[str]] = None,
        also: Optional[Sequence[str]] = None,
        txn: Optional[int] = None,
        task: Optional[str] = None,
        owner: Optional[str] = None,
        workspace: Optional[str] = None,
        attention: Optional[str] = None,
        coalesce_ms: Optional[int] = None,
        buffer: Optional[int] = None,
        as_user: Optional[str] = None,
        resume: bool = True,
    ) -> EventStream:
        """The repository's event stream (spec/grpc.md "Events"): work begun and ended, what it read and wrote,
        syncs, warnings, readiness, landings and their outcome, in revision order, as dicts (the JSON form of
        ``mascc events --json``). From ``since`` (replayed from the store, then live), else from now. ``for e in
        m.events(kinds=["landed"])``; the opt-in kinds (``state``, ``target-moved``, ``peeked``) are sent only when
        ``kinds`` or ``also`` names them: ``also=["peeked"]`` is every default kind and ``peeked`` (also a default kind
        a later server adds); ``stream.close()`` ends it; ``stream.revision`` is where to resume. A gap (the
        server could not hold more for a slow reader) is given as ``{"kind": "gap", "resumeFrom": ...}`` and resumed
        from there, unless ``resume=False``. The stream raises ``invalid`` for an unknown kind or attention."""
        if self._closed:
            raise _closed()

        def request(frm: Optional[int]) -> Any:
            return events_request(frm, kinds, txn, task, owner, workspace, attention, coalesce_ms, buffer, as_user, also)

        st = EventStream(self._ensure_conn, failure, request, since, resume, lambda: not self._closed)
        with self._listeners_lock:
            self._streams.add(st)
        return st

    def on(self, kind: str, fn: Callable[[Dict[str, Any]], Any]) -> int:
        """``on("landed", fn)`` (and ``begun``, ``ended``, ``read``, ``wrote``, ``synced``, ``warned``, ``ready``,
        ``invalidated``, ``landing``, ``rejected``, ``deferred``, ``policy``, ``state``, ``target-moved``): call ``fn(event)`` with each
        new event of that kind on the event stream (``events()``), from now on, of every work, on a thread of its own.
        A ``state`` event (opt-in on the stream: this subscription names it) carries a work's state, as ``state()``
        gives it, under ``event["state"]``; its ``work`` is None for a branch's (outer) state. Returns a handle for
        ``off``."""
        if kind not in EVENT_KINDS:
            raise MasccError(ErrorCode.INVALID, f"no event kind {kind!r}: the kinds are {', '.join(EVENT_KINDS)}")
        st = self.events(kinds=[kind])

        def run() -> None:
            try:
                for e in st:
                    if e.get("kind") == kind:
                        self._safely(fn, e)
            except MasccError as err:
                self._report(err)

        threading.Thread(target=run, name=f"mascc-on-{kind}", daemon=True).start()
        with self._listeners_lock:
            h = next(self._next_listener)
            self._on_streams[h] = st
        return h

    def on_error(self, fn: ErrorFn) -> int:
        """Errors from background work: delivering invalidations, keeping leases alive, reconnecting, an automatic
        sync in ``observe``, and exceptions raised by listeners. Without an error listener, ``observe`` raises its
        automatic sync's error and the background threads write theirs to stderr. Returns a handle for ``off``."""
        with self._listeners_lock:
            h = next(self._next_listener)
            self._error[h] = fn
        return h

    def off(self, handle: int) -> bool:
        """Remove a listener (False: no such listener). With no invalidate or event listener left, the watch ends."""
        with self._listeners_lock:
            st = self._on_streams.pop(handle, None)
        if st is not None:
            st.close()
            return True
        with self._listeners_lock:
            found = any(d.pop(handle, None) is not None for d in (self._invalidate, self._event, self._error))
            none_left = not self._invalidate and not self._event
        if found and none_left:
            self._stop_watch()
        return found

    def hook(self, payload: Dict[str, Any], *, agent: Optional[str] = None, owner: Optional[str] = None, task: Optional[str] = None, workspace: Optional[str] = None, sync: Optional[str] = None, harness: Optional[str] = None, cwd: Optional[str] = None) -> HookResult:
        """For custom agents, report reads, writes and searches with ``txn.observe()`` or send
        normalized events to the CLI with ``mascc hook --agent generic``.

        Hand a harness's hook payload (Claude Code's or Codex's hook input) to the server, which runs the event as
        ``mascc hook`` would, with this identity instead of an environment (``MASCC_AGENT``, ``MASCC_OWNER``,
        ``MASCC_TASK``, ``MASCC_WORKSPACE``, ``MASCC_SYNC``; ``harness``: ``claude-code`` or ``codex``): no process
        per event, one server for every agent and user. ``cwd`` default: the payload's. Errors: ``closed``,
        ``unsupported`` (over TCP)."""
        req = P.hook_request(payload, agent=agent, owner=owner, task=task, workspace=workspace, sync=sync, harness=harness, cwd=cwd)
        return P.decode_hook(self._call("hook", lambda: req))

    def end_turn(self, cwd: str, session: str, *, agent: Optional[str] = None, owner: Optional[str] = None, harness: Optional[str] = None) -> HookResult:
        """The end of an agent's turn for a harness that runs no hooks: the ``Stop`` event of ``session`` in the
        workspace at ``cwd``. With ``automation.landing: on-turn`` it lands the workspace's committed work."""
        payload = {"hook_event_name": "Stop", "session_id": session, "cwd": os.path.abspath(cwd), "stop_hook_active": False}
        return self.hook(payload, agent=agent, owner=owner, harness=harness, cwd=cwd)

    def revision(self) -> int:
        """The store's revision (store.md §5.1). Errors: ``closed``."""
        r = self._call("revision", pb.RevisionRequest)
        return int(r.header.revision)

    def reload_policy(self) -> PolicyReload:
        """Read the repository's policy files now (spec/sdk.md ``reloadPolicy``): what changed since mascc last looked,
        what of it applies at once (to work in progress too) and what to new work only (the isolation level). Every
        call reads the files anyway and the server looks at each tick; this is for an answer now, after writing the
        local policy. A change is recorded once, as a ``policy`` event on ``events()``. Errors: ``closed``, ``policy``
        (a file doesn't load)."""
        return P.decode_reload_policy(self._call("reload_policy", pb.ReloadPolicyRequest))

    def state(self, work: Optional[str] = None, level: Optional[str] = None, as_user: Optional[str] = None) -> List[WorkState]:
        """Where works stand against their target (spec/sdk.md ``state``), one dict per work, the JSON
        form ``mascc state --json`` prints (camelCase keys). Nothing changes.

        ``work``: a transaction id (``"12"``), a workspace id or name, a branch or a task; None: every open work (at the
        outer level, every branch with a summary). ``level``: ``"inner"`` (what the store knows of the work) or
        ``"outer"`` (what the branch alone says); None: inner when the store has the work, else outer. ``as_user``:
        who asks (``signals.events`` privacy; honoured on the Unix socket only).

        A state has ``level``; ``work`` (inner: ``txn``, ``session``, ``agent``, ``owner``, ``workspace``,
        ``workspaceName``, ``branch``, ``task``; outer: ``branch``, ``author`` {``name``, ``email``}, ``published``,
        ``summary``); ``status``; ``target``; ``head``; ``targetTip``; ``behind`` {``count``, ``by``, ``commits``: [{
        ``commit``, ``author``, ``subject``, ``time``, ``landing``: None or {``txn``, ``work``, ``who``,
        ``sentence``}}]}; ``ahead`` {``count``, ``commits``, ``fileCount``, ``files``, ``uncommitted``: None or
        {``fileCount``, ``files``}}; ``fits`` (None, or {``clean``, ``units``: [{``path``, ``lines``, ``whole``?,
        ``symbols``?, ``names``?}], ``at``}: would syncing the target in be clean); ``landing`` {``status``: ``none``,
        ``in-progress``, ``landed``, ``rejected``, ``deferred`` or ``partial``, and ``by``, ``since``, ``commit``,
        ``at``, ``sentence``, ``findings`` as they apply}; ``lander``; ``asOf``; ``unknown`` (what the level cannot
        know); ``private`` (present when ``ahead`` and ``fits`` were left out of another user's open work).

        ``m.on("state", fn)`` hears a state each time one changes. Errors: ``closed``; ``invalid`` (a level other than
        inner or outer, no such work)."""
        return P.decode_state(self._call("state", lambda: P.state_request(work, level, as_user)))

    def status(self) -> ServerStatus:
        """The server's ``Status``: hook events served, watches, events kept, leases, gRPC calls served."""
        return P.decode_status(self._call("status", pb.StatusRequest))

    def lease_grant(self, session: str, ttl: Optional[float] = None) -> LeaseGrant:
        """Grant a server lease to ``session`` (``ttl`` seconds, default the server's 60). Not kept alive by this
        client, and not revoked by ``close``: call ``lease_keepalive``, or make calls of work in the session
        (``observe``, ``read``, ``sync``, ``prepare``, ``commit``, ``abort``). Errors: ``invalid``."""
        return P.decode_lease_grant(self._call("lease_grant", lambda: P.lease_grant_request(session, ttl)))

    def lease_keepalive(self, lease: int) -> LeaseKeepalive:
        """Errors: ``lease-expired``."""
        return P.decode_lease_keepalive(self._call("lease_keepalive", lambda: pb.LeaseKeepAliveRequest(lease=lease)))

    def lease_revoke(self, lease: int) -> LeaseRevoke:
        """Revoke a lease: its session's transactions expire at once (not aborted). Errors: ``lease-expired``."""
        with self._leases_lock:
            for s, i in list(self._leases.items()):
                if i == lease:
                    del self._leases[s]
        return P.decode_lease_revoke(self._call("lease_revoke", lambda: pb.LeaseRevokeRequest(lease=lease)))

    def format(self, warnings: Warnings) -> str:
        """The text block the hooks put in the agent's context; ``""`` for no warnings."""
        return format_warnings(warnings)

    def close(self) -> None:
        """Revoke the leases this ``Mascc`` granted to its sessions (their transactions expire: they stay open and
        landable), end the watch, stop the background threads, remove the listeners, close the connection. Safe to
        call twice. After it, every call raises ``closed``. A server the SDK started is not stopped (it exits with
        this process)."""
        if self._closed:
            return
        with self._leases_lock:
            leases = list(self._leases.values())
            self._leases.clear()
        c = self._conn
        if c is not None and c.alive:
            for lease in leases:
                try:
                    c.call("lease_revoke", pb.LeaseRevokeRequest(lease=lease), timeout=self._o.hello_timeout)
                except MasccError:
                    pass  # expired already, or the server is gone: nothing to revoke
        self._closed = True
        with self._listeners_lock:
            self._invalidate.clear()
            self._event.clear()
            self._error.clear()
            streams = list(self._streams)
            self._streams.clear()
            self._on_streams.clear()
        for st in streams:
            st.close()
        self._stop_watch()
        with self._wake:
            self._kicked = True
            self._wake.notify_all()
        self._events.put(None)
        with self._conn_lock:
            c, self._conn = self._conn, None
        if c is not None:
            c.close()
        me = threading.current_thread()
        for t in (self._dispatcher, self._supervisor):
            if t is not me and t.is_alive():
                t.join(timeout=5)
        self._address.release()

    def __enter__(self) -> "Mascc":
        return self

    def __exit__(self, *exc: Any) -> None:
        self.close()

    def __repr__(self) -> str:
        return f"Mascc({self._loc.repo!r}, closed={self._closed})"

    # ------------------------------------------------ connection

    def _try_connect(self) -> Optional[_Connection]:
        """A connection whose ``Open`` succeeded, or None when no server answers. Other errors (``policy``,
        ``invalid``, ``not-enabled``) are raised."""
        c = _Connection(self._address, self._metadata, self._on_lost)
        try:
            r = c.call("open", pb.OpenRequest(options=self._options_msg), timeout=self._o.hello_timeout)
        except MasccConnectionError:
            c.close()
            return None
        except BaseException:
            c.close()
            raise
        c.hello = P.decode_open(r)
        c.watch_state()
        return c

    def _connect_new(self) -> _Connection:
        c = self._try_connect()
        if c is not None:
            return c
        if not self._o.auto_start or self._address.is_tcp:
            if self._address.is_tcp:
                raise MasccConnectionError(f"the coordinator at {self._address.target()} does not answer (a client never starts a coordinator on another machine)")
            raise no_server(self._address.path)
        spawned: Spawned = spawn_server(self._cmd, self._loc.repo)
        deadline = time.monotonic() + self._o.start_timeout
        try:
            while True:
                c = self._try_connect()
                if c is not None:
                    return c
                if spawned.exited() is not None:
                    if not spawned.another_serves():
                        raise spawned.failure(self._address.path)
                    # It found the store served, yet nothing answers: a server that just died (killed, say) whose
                    # lock outlived it a moment. Start one again.
                    spawned.release()
                    spawned = spawn_server(self._cmd, self._loc.repo)
                if time.monotonic() > deadline:
                    raise MasccConnectionError(
                        f"mascc serve did not answer at {self._address.path} within {self._o.start_timeout} s {spawned.stderr()}".rstrip()
                    )
                time.sleep(0.05)
        finally:
            spawned.release()

    def _ensure_conn(self) -> _Connection:
        with self._conn_lock:
            if self._closed:
                raise _closed()
            c = self._conn
            if c is not None and c.alive:
                return c
            c = self._connect_new()
            if self._closed:
                c.close()
                raise _closed()
            again = self._connected_once
            if again:
                try:
                    self._restore_leases(c)
                except BaseException:
                    c.close()
                    raise
            # The connection is the current one before the watch resumes on it: an event it delivers comes from
            # the server ``server`` names (the lock keeps the other callers out until the watch is there).
            self._conn = c
            self._connected_once = True
            if again and self._watch_wanted():
                try:
                    self._start_watch(c)
                except BaseException:
                    c.close()
                    raise
            return c

    def _restore_leases(self, c: _Connection) -> None:
        """After a reconnection: the leases this client keeps alive are kept alive at once, and granted again where
        the server does not know them (a new server: leases live in its memory); then (``_ensure_conn``) the watch
        resumes from the newest revision seen. Transactions need nothing: a handle is valid on any connection."""
        with self._leases_lock:
            leases = list(self._leases.items())
        for session, lease in leases:
            try:
                c.call("lease_keepalive", pb.LeaseKeepAliveRequest(lease=lease))
            except MasccError as e:
                if e.code != ErrorCode.LEASE_EXPIRED:
                    raise
                g = P.decode_lease_grant(c.call("lease_grant", P.lease_grant_request(session, self._o.lease_ttl)))
                with self._leases_lock:
                    if session in self._leases:
                        self._leases[session] = g.lease

    def _on_lost(self, c: _Connection) -> None:
        if self._closed:
            return
        with self._wake:
            self._kicked = True
            self._wake.notify_all()

    def _call(self, op: str, request: Callable[[], Any], timeout: Optional[float] = None) -> Any:
        """One call, on the current connection (connecting, or starting a server, if needed). A call that never
        reached a server is sent again on a new connection; one whose connection dropped after it was sent is sent
        again once if it is in ``RETRIED_OPS``, else it raises ``connection``."""
        for attempt in (0, 1):
            c = self._ensure_conn()
            try:
                return c.call(op, request(), timeout)
            except _NotSent:
                if self._closed:
                    raise _closed() from None
                if attempt == 0:
                    continue
                raise
            except _Lost:
                if self._closed:
                    raise _closed() from None
                if attempt == 0 and op in P.RETRIED_OPS:
                    continue
                raise
        raise AssertionError("unreachable")

    # ------------------------------------------------ leases

    def _ensure_lease(self, session: str) -> None:
        if self._o.lease_ttl is None:
            return
        with self._leases_lock:
            if session in self._leases:
                return
        g = P.decode_lease_grant(self._call("lease_grant", lambda: P.lease_grant_request(session, self._o.lease_ttl)))
        with self._leases_lock:
            self._leases.setdefault(session, g.lease)
        with self._wake:
            self._wake.notify_all()

    def _keepalive(self) -> None:
        with self._leases_lock:
            leases = list(self._leases.items())
        for session, _ in leases:
            with self._leases_lock:
                sent = self._leases.get(session)
            if sent is None:
                continue  # revoked meanwhile
            try:
                self._call("lease_keepalive", lambda: pb.LeaseKeepAliveRequest(lease=sent))
            except MasccError as e:
                if self._closed:
                    return
                if e.code == ErrorCode.LEASE_EXPIRED:
                    # Expired (a pause longer than the TTL) or unknown (a new server): grant it again, unless the
                    # session's lease was revoked or replaced while the keepalive was on its way.
                    with self._leases_lock:
                        if self._leases.get(session) != sent:
                            continue
                        self._leases.pop(session, None)
                    try:
                        self._ensure_lease(session)
                    except MasccError as e2:
                        self._report(e2)
                else:
                    self._report(e)

    def _supervise(self) -> None:
        """Keep the leases alive (every third of their TTL) and reconnect when the connection drops while leases or
        a watch need it."""
        next_keepalive = time.monotonic()
        backoff = 0.0
        while not self._closed:
            ttl = self._o.lease_ttl
            with self._leases_lock:
                has_leases = bool(self._leases)
            every = max(0.05, ttl / 3) if (ttl and has_leases) else 1.0
            wait = max(0.0, min(next_keepalive - time.monotonic(), every)) if has_leases else every
            with self._wake:
                if not self._kicked:
                    self._wake.wait(max(wait, backoff))
                self._kicked = False
            if self._closed:
                return
            c = self._conn
            if (c is None or not c.alive) and (has_leases or self._watch_wanted()):
                try:
                    self._ensure_conn()
                    backoff = 0.0
                except MasccError as e:
                    if self._closed:
                        return
                    self._report(e)
                    backoff = min(max(backoff * 2, 0.25), 5.0)
                    continue
            if has_leases and time.monotonic() >= next_keepalive:
                self._keepalive()
                next_keepalive = time.monotonic() + every

    # ------------------------------------------------ listeners and the watch

    def _add(self, d: Dict[int, Any], fn: Any) -> int:
        if self._closed:
            raise _closed()
        with self._listeners_lock:
            h = next(self._next_listener)
            d[h] = fn
        self._want_watch()
        return h

    def _has_invalidate_listeners(self) -> bool:
        with self._listeners_lock:
            return bool(self._invalidate)

    def _watch_wanted(self) -> bool:
        with self._listeners_lock:
            return bool(self._invalidate or self._event)

    def _want_watch(self) -> None:
        """A watch on the current connection, started if there is none (it is a call that only looks: sent again
        once when its connection drops)."""
        for attempt in (0, 1):
            with self._conn_lock:
                c = self._ensure_conn()
                with self._watch_lock:
                    w = self._watch
                    if w is not None and w.conn is c and c.alive:
                        return
                try:
                    self._start_watch(c)
                    return
                except (_NotSent, _Lost):
                    if self._closed:
                        raise _closed() from None
                    if attempt == 1:
                        raise

    def _start_watch(self, c: _Connection) -> None:
        """Watch from the newest revision seen (the store's revision, the first time). A revision the server no
        longer keeps (``compacted``): watch from its compact revision, and read the state again (invalidations)."""
        with self._watch_lock:
            cursor = self._cursor
        try:
            self._open_watch(c, cursor)
        except CompactedError as e:
            self._open_watch(c, e.compact_revision or 0)
            self._events.put(("refresh", None))

    def _open_watch(self, c: _Connection, from_revision: Optional[int]) -> None:
        """Start the stream and its reader thread; return once the server said ``created`` (so the events after
        this call are seen), or raise its error."""
        call = c.stub.Watch(P.watch_request(from_revision, self._o.signals), metadata=c.metadata)
        w = _Watch(call, c)
        ready: "queue.Queue[Optional[BaseException]]" = queue.Queue()
        threading.Thread(target=self._read_watch, args=(w, ready), name="mascc-watch", daemon=True).start()
        try:
            err = ready.get(timeout=max(10.0, 5 * self._o.hello_timeout))
        except queue.Empty:
            call.cancel()
            raise MasccConnectionError("mascc serve did not answer `watch` in time") from None
        if err is not None:
            raise err

    def _read_watch(self, w: _Watch, ready: "queue.Queue[Optional[BaseException]]") -> None:
        started = False
        try:
            for resp in w.call:
                kind = resp.WhichOneof("kind")
                if kind == "created":
                    w.id = resp.created.watch_id
                    with self._watch_lock:
                        old, self._watch = self._watch, w
                        frm = int(resp.created.from_revision)
                        if self._cursor is None or frm > self._cursor:
                            self._cursor = frm
                    if old is not None and old is not w:
                        old.call.cancel()
                    started = True
                    ready.put(None)
                elif kind == "event":
                    with self._watch_lock:
                        rev = int(resp.event.revision)
                        if self._cursor is None or rev > self._cursor:
                            self._cursor = rev
                    self._events.put(("event", P.watch_event_json(resp.event, w.id)))
                elif kind == "compacted":
                    # It read too slowly and the stream ends: the dispatcher watches again and reads the state again.
                    self._forget_watch(w)
                    cr = int(resp.compacted.compact_revision)
                    with self._watch_lock:
                        self._cursor = max(self._cursor or 0, cr)
                    self._events.put(("event", P.compacted_event(cr, int(resp.header.revision), w.id)))
                    return
        except grpc.RpcError as e:
            if not started:
                ready.put(failure(w.conn, "watch", e))
                return
            if e.code() != grpc.StatusCode.CANCELLED and self._forget_watch(w) and not self._closed:
                w.conn.lost()  # the server went away: the supervisor reconnects and watches again
            return
        finally:
            if not started:
                ready.put(MasccConnectionError("mascc serve ended the watch before it started"))
        if self._forget_watch(w) and not self._closed:
            w.conn.lost()

    def _forget_watch(self, w: _Watch) -> bool:
        """It is no longer the watch (True if it was)."""
        with self._watch_lock:
            if self._watch is w:
                self._watch = None
                return True
            return False

    def _stop_watch(self) -> None:
        with self._watch_lock:
            w, self._watch = self._watch, None
        if w is not None:
            w.call.cancel()

    def _dispatch_loop(self) -> None:
        while True:
            item = self._events.get()
            if item is None:
                return
            batch = [item]
            while True:
                try:
                    nxt = self._events.get_nowait()
                except queue.Empty:
                    break
                if nxt is None:
                    return
                batch.append(nxt)
            try:
                self._dispatch(batch)
            except BaseException as e:  # never let the dispatcher die
                if not self._closed:
                    self._report(e)

    def _dispatch(self, batch: List[Tuple[str, Any]]) -> None:
        fetch: List[Transaction] = []
        all_txns = False
        events: List[WatchEvent] = []
        with self._txns_lock:
            txns = list(self._txns)
        for kind, payload in batch:
            if kind == "refresh":
                if payload is None:
                    all_txns = True
                elif payload not in fetch:
                    fetch.append(payload)
                continue
            ev = P.decode_watch_event(payload)
            events.append(ev)
            if ev.event == "compacted":
                # The watch read too slowly and ended: watch again from where the server can, read the state again.
                all_txns = True
                if self._watch_wanted() and not self._closed:
                    try:
                        self._want_watch()
                    except MasccError as e:
                        self._report(e)
                continue
            if ev.event == "invalidate":
                for t in txns:
                    if t not in fetch and P.is_for(ev, t._handle, t._id):
                        fetch.append(t)
        with self._listeners_lock:
            event_fns = list(self._event.values())
        for ev in events:
            for efn in event_fns:
                self._safely(efn, ev)
        if all_txns:
            fetch = txns
        if not fetch or not self._has_invalidate_listeners():
            return
        for t in fetch:
            if self._closed:
                return
            try:
                ws = t.invalidations()
            except MasccError as e:
                if not self._closed:
                    self._report(e)
                continue
            with self._listeners_lock:
                inv_fns = list(self._invalidate.values())
            for w in ws:
                for ifn in inv_fns:
                    self._safely(ifn, w, t)

    def _safely(self, fn: Callable[..., Any], *args: Any) -> None:
        try:
            fn(*args)
        except Exception as e:
            self._report(e)

    def _report(self, e: BaseException) -> bool:
        """An error in background work: to the error listeners; False when there are none (then to stderr)."""
        with self._listeners_lock:
            fns = list(self._error.values())
        for fn in fns:
            try:
                fn(e)
            except Exception as e2:  # an error listener's own error
                print(f"mascc: an on_error listener failed: {e2!r}", file=sys.stderr)
        if not fns:
            print(f"mascc: {e}", file=sys.stderr)
        return bool(fns)


# ---------------------------------------------------------------- Workspaces


class Workspaces:
    """``Mascc.workspaces``: the workspaces mascc knows."""

    def __init__(self, m: Mascc) -> None:
        self._m = m

    def register(self, kind: str, locator: str, owner: Optional[str] = None) -> Workspace:
        """Tell mascc about a workspace a harness made itself, by its kind and where it is (``git-worktree``: any
        directory inside it; ``clone``: the clone's directory, whose ``origin`` is the repository's shared remote;
        both made absolute), and get it with its id. ``owner``: who it is for (an agent session's id). Registering
        it again is harmless. Errors: ``unsupported`` (a kind this version can't register: every kind but
        ``git-worktree`` and ``clone``), ``not-a-workspace``, ``closed``."""
        req = P.register_workspace_request(kind, locator, owner)
        return P.decode_workspace(self._m._call("register_workspace", lambda: req))

    def list(self, kind: Optional[str] = None) -> List[Workspace]:
        """The workspaces mascc knows (only those of ``kind``, if given). Errors: ``closed``."""
        req = P.list_workspaces_request(kind)
        return P.decode_list_workspaces(self._m._call("list_workspaces", lambda: req))


# ---------------------------------------------------------------- Transaction


class Transaction:
    """One workspace's transaction (spec/sdk.md ``Transaction``), from its first observation until it lands
    (``commit``) or is aborted. Made by ``Mascc.begin``; methods act on the newest open transaction of the
    workspace. ``==`` is identity: listeners get the object ``begin`` returned."""

    def __init__(self, m: Mascc, h: TxnHandle) -> None:
        self._m = m
        self._handle = h
        self._id: Optional[int] = h.id
        # A clone of this machine on a coordinator on another machine: its root (it publishes before reads of it).
        self._clone: Optional[str] = None

    @property
    def workspace_id(self) -> str:
        """The id of the transaction's workspace (``Workspace.id``)."""
        return self._handle.workspace_id

    @property
    def session(self) -> str:
        return self._handle.session

    @property
    def agent(self) -> Optional[str]:
        return self._handle.agent

    @property
    def task(self) -> Optional[str]:
        return self._handle.task

    @property
    def id(self) -> Optional[int]:
        """The store id of the workspace's open transaction, as last seen (None before the first observation)."""
        return self._id

    def __repr__(self) -> str:
        return f"Transaction(workspace_id={self.workspace_id!r}, session={self.session!r}, id={self._id})"

    def _txn(self) -> Any:
        return P.handle_message(self._handle, self._id)

    def lease(self) -> Optional[Lease]:
        """The store lease of the workspace's open transaction (``state``: ``active``, ``expired`` or ``none``), or
        None when none is open."""
        return P.decode_lease(self._m._call("lease", lambda: pb.TxnLeaseRequest(txn=self._txn())))

    def observe(self, o: Union[Observation, Mapping[str, Any]]) -> ObserveResult:
        """Record one thing the agent did (``ReadObservation``, ``WriteObservation``, ``SearchObservation``) as one
        tool call; warnings for other transactions are queued at once. Under ``automation.sync: auto`` it may then
        merge the target into the workspace (``result.sync``); that sync's error goes to the ``on_error`` listeners,
        else it is raised (the observation is recorded either way). Errors: ``closed``, ``PolicyError``."""
        obs = P.observation_message(o)
        self._publish()
        r, sync_error = P.decode_observe(self._m._call("observe", lambda: pb.ObserveRequest(txn=self._txn(), observation=obs)))
        if r.txn is not None:
            self._id = r.txn
        if sync_error is not None and not self._m._report(sync_error):
            raise sync_error
        return r

    def invalidations(self, *, filter: Optional[WarningFilter] = None, digest: bool = False, silent: bool = False) -> Warnings:  # noqa: A002
        """What other transactions changed that this one read or calls, most severe first; marks them delivered.
        ``filter``: only these (default: ``open``'s ``signals``); the coordinator keeps the others queued. ``digest``,
        ``silent``: also the warnings held at those delivery levels (the policy's ``signals.delivery``)."""
        return P.decode_invalidations(self._m._call("invalidations", lambda: P.invalidations_request(self._txn(), filter if filter is not None else self._m._o.signals, digest, silent)))

    def read(self, target: str, isolation: str = P.READ_UNCOMMITTED) -> UncommittedRead:
        """Other transactions' uncommitted changes for a file (workspace-relative path) or a symbol. Recorded as a dirty
        read. Errors: ``unsupported`` (another isolation), ``uncommitted-off``."""
        return P.decode_read(self._m._call("read", lambda: P.read_request(self._handle_now(), target, isolation)))

    def sync(self) -> SyncResult:
        """Merge the target into the workspace now, if it is safe (``SyncMerged``), else ``SyncSkipped`` with why."""
        return P.decode_sync(self._m._call("sync", lambda: pb.SyncRequest(txn=self._txn())))

    def validate(self, *, target: Optional[str] = None, live: bool = False) -> List[Finding]:
        """Would it land? The findings ``mascc check`` shows. Errors: ``no-target``, ``PolicyError``."""
        self._publish()
        return P.decode_validate(self._m._call("validate", lambda: P.validate_request(self._handle_now(), target, live)))

    def commit(
        self,
        *,
        target: Optional[str] = None,
        force: bool = False,
        dry_run: bool = False,
        accept: Optional[Sequence[str]] = None,
        max_attempts: Optional[int] = None,
        no_defer: bool = False,
        expect: Optional[Mapping[str, Any]] = None,
    ) -> LandResult:
        """Validate and land, as ``mascc land``. A rejection is a result. ``expect={"target_tip": ..., "revision":
        ...}``: land only if the target's tip (and the store's revision) are still these, else ``ConflictError``
        with the current values. Work that landed already (mascc's own landing at the end of a turn, another
        caller's, or this call's whose answer was lost) is answered with that landing: ``result`` landed and
        ``already_landed`` (who, when, which commit); so a commit whose connection dropped is sent once more (spec/sdk.md
        "Landing work twice"). Errors: ``no-target``, ``no-transaction``, ``conflict``, ``PolicyError``,
        ``connection`` (lost twice: ``commit()`` again answers whether it landed)."""
        f = P.commit_fields(target, force, dry_run, accept, max_attempts, no_defer, expect)
        self._publish()
        return P.decode_commit(self._m._call("commit", lambda: P.commit_request(self._handle_now(), f)))

    def prepare(self, *, target: Optional[str] = None) -> PrepareResult:
        """Two-phase commit's prepare, as ``mascc prepare``. ``result.base`` and ``result.revision`` are what
        ``commit(expect=...)`` takes. Errors: ``no-transaction``, ``no-target``."""
        self._publish()
        return P.decode_prepare(self._m._call("prepare", lambda: P.prepare_request(self._handle_now(), target)))

    def abort(self, *, reason: Optional[str] = None, redo: bool = False) -> AbortResult:
        """Abort the newest open transaction, as ``mascc abort``. Errors: ``no-transaction``."""
        return P.decode_abort(self._m._call("abort", lambda: P.abort_request(self._handle_now(), reason, redo)))

    def _publish(self) -> None:
        """A clone of this machine on a coordinator on another machine publishes its state first, with the
        coordinator's ``Publish`` call (git runs here, not the mascc binary). A failure is not the caller's: the
        coordinator reads what was published before."""
        clone = self._clone
        if clone is None:
            return
        req = publish_request(self.workspace_id, clone)
        if req is None:
            return
        try:
            self._m._call("publish", lambda: req)
        except MasccError:
            pass

    def _handle_now(self) -> TxnHandle:
        """The handle with the newest id seen."""
        h = self._handle
        if h.id == self._id:
            return h
        return TxnHandle(workspace_id=h.workspace_id, session=h.session, id=self._id, agent=h.agent, task=h.task)


def publish_request(workspace_id: str, root: str) -> Any:
    """The ``Publish`` request of a joined clone's current state (None: it can't be read)."""
    st = clone_state(root)
    if st is None:
        return None
    files = [pb.PublishedFile(path=f["path"], content=f.get("content"), executable=bool(f.get("executable"))) for f in st["files"]]
    return pb.PublishRequest(
        workspace_id=workspace_id,
        head=st["head"],
        branch=st["branch"],
        bundle=st["bundle"],
        files=files,
        merging=st["merging"],
        rebasing=st["rebasing"],
        busy=st["busy"],
        reflog=st["reflog"],
    )
