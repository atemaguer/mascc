"""The types of the SDK as dataclasses: the primitives of spec/sdk.md, in their JSON shape (camelCase on the wire;
the messages of mascc.v1, spec/grpc.md, are turned into it by ``_protocol``).

Attributes are snake_case; ``from_json`` reads the camelCase wire names and ``to_json`` writes them back. Fields a
newer server adds are kept in ``extra`` (and written back by ``to_json``), never an error. A field the server leaves
out is ``None`` (or its default). Closed sets of strings (``LeaseState``, ``LandOutcome``, ``SyncSkipReason``) are
``str`` enums: a value is equal to its string, and a value this client does not know stays a plain ``str``.
"""

from __future__ import annotations

import dataclasses
import enum
import re
from typing import Any, Callable, Dict, Iterator, List, Mapping, Optional, Sequence, Tuple, Type, TypeVar, Union, overload

__all__ = [
    "HookResult",
    "Lines",
    "LeaseState",
    "LandOutcome",
    "SyncSkipReason",
    "ReadObservation",
    "WriteObservation",
    "SearchObservation",
    "Tool",
    "Observation",
    "Source",
    "InvalidatedRead",
    "Warning",
    "Hunk",
    "EnvelopeWho",
    "EnvelopeWhy",
    "Touch",
    "Order",
    "Envelope",
    "WarningFilter",
    "Warnings",
    "Lease",
    "PeerWork",
    "Green",
    "PeerVersion",
    "UncommittedRead",
    "LandedWork",
    "AdaptNow",
    "AdaptSite",
    "AdaptCaller",
    "AdaptItem",
    "SyncMerged",
    "SyncSkipped",
    "SyncResult",
    "FindingOther",
    "Caller",
    "Finding",
    "CheckRun",
    "Held",
    "ReadVersion",
    "PreparedInfo",
    "AlreadyLanded",
    "LandResult",
    "PrepareResult",
    "PolicyReload",
    "AbortResult",
    "ObserveResult",
    "TxnHandle",
    "Workspace",
    "is_workspace_id",
    "Hello",
    "LeaseGrant",
    "LeaseKeepalive",
    "LeaseRevoke",
    "ServerLease",
    "ServerStatus",
    "WatchEvent",
    "sync_result_from_json",
]

Lines = Tuple[int, int]
"""A 1-based line range, both ends included: ``(start, end)``; ``[start, end]`` in JSON."""

Json = Dict[str, Any]
T = TypeVar("T", bound="_Wire")


# ---------------------------------------------------------------- closed sets


class LeaseState(str, enum.Enum):
    """``active``, ``expired`` (locks and reservation released; the work is still open and landable), ``none`` (no
    lease yet)."""

    ACTIVE = "active"
    EXPIRED = "expired"
    NONE = "none"

    def __str__(self) -> str:
        return self.value


class LandOutcome(str, enum.Enum):
    """What a landing decided (``LandResult.result``)."""

    LANDED = "landed"
    REJECTED = "rejected"
    WOULD_LAND = "would-land"
    DEFERRED = "deferred"
    PARTIAL = "partial"

    def __str__(self) -> str:
        return self.value


class SyncSkipReason(str, enum.Enum):
    """Why ``sync()`` did not merge (``SyncSkipped.reason``)."""

    NOT_CLEAN = "not_clean"
    IN_PROGRESS_OP = "in_progress_op"
    BUDGET = "budget"
    POLICY = "policy"
    NO_CHANGE = "no_change"
    NOT_RELEVANT = "not_relevant"
    FAILED = "failed"

    def __str__(self) -> str:
        return self.value


E = TypeVar("E", bound=enum.Enum)


def _enum(cls: Type[E]) -> Callable[[Any], Any]:
    def dec(v: Any) -> Any:
        try:
            return cls(v)
        except ValueError:
            return v  # a value from a newer server: kept as it is

    return dec


# ---------------------------------------------------------------- the machinery


def _wire(
    name: str,
    *,
    dec: Optional[Callable[[Any], Any]] = None,
    omit: bool = False,
    default: Any = dataclasses.MISSING,
    factory: Any = dataclasses.MISSING,
) -> Any:
    """A dataclass field: its wire name, how to decode it, and whether ``to_json`` leaves it out when it is None
    (or empty / False, for the fields the Rust SDK leaves out then)."""
    md = {"wire": name, "dec": dec, "omit": omit}
    if factory is not dataclasses.MISSING:
        return dataclasses.field(default_factory=factory, metadata=md)
    return dataclasses.field(default=default, metadata=md)


def _encode(v: Any) -> Any:
    if isinstance(v, _Wire):
        return v.to_json()
    if isinstance(v, enum.Enum):
        return v.value
    if isinstance(v, (list, tuple)):
        return [_encode(x) for x in v]
    if isinstance(v, dict):
        return {k: _encode(x) for k, x in v.items()}
    return v


def _empty(v: Any) -> bool:
    return v is None or v is False or (isinstance(v, (list, tuple, dict)) and len(v) == 0)


class _Wire:
    """from_json / to_json for the dataclasses below, driven by their fields' metadata."""

    @classmethod
    def from_json(cls: Type[T], d: Mapping[str, Any]) -> T:
        if not isinstance(d, Mapping):
            raise TypeError(f"{cls.__name__}.from_json takes a JSON object, not {type(d).__name__}")
        kwargs: Dict[str, Any] = {}
        known = set()
        for f in dataclasses.fields(cls):  # type: ignore[arg-type]
            wire = f.metadata.get("wire", f.name)
            known.add(wire)
            if wire in d:
                v = d[wire]
                dec = f.metadata.get("dec")
                kwargs[f.name] = dec(v) if (dec is not None and v is not None) else v
            elif f.default is dataclasses.MISSING and f.default_factory is dataclasses.MISSING:
                kwargs[f.name] = None  # left out by the server: None, not an error
        obj = cls(**kwargs)
        extra = {k: v for k, v in d.items() if k not in known}
        object.__setattr__(obj, "_extra", extra)
        return obj

    def to_json(self) -> Json:
        out: Json = {}
        for f in dataclasses.fields(self):  # type: ignore[arg-type]
            v = getattr(self, f.name)
            if f.metadata.get("omit") and _empty(v):
                continue
            out[f.metadata.get("wire", f.name)] = _encode(v)
        for k, v in self.extra.items():
            out.setdefault(k, v)
        return out

    @property
    def extra(self) -> Json:
        """The fields this client does not know (from a newer server), as they came."""
        return getattr(self, "_extra", None) or {}


def _lines(v: Any) -> Lines:
    return (int(v[0]), int(v[1]))


def _obj(cls: Type[T]) -> Callable[[Any], T]:
    return cls.from_json


def _list(cls: Type[T]) -> Callable[[Any], List[T]]:
    return lambda v: [cls.from_json(x) for x in v]


# ---------------------------------------------------------------- observations


@dataclasses.dataclass
class Tool(_Wire):
    """The tool call that made a change: its name and input, e.g. ``Tool("Edit", {"file_path": ...})``."""

    name: str = _wire("name")
    input: Any = _wire("input", default=None)


@dataclasses.dataclass
class ReadObservation(_Wire):
    """The agent read a file (or part of it)."""

    path: str = _wire("path")
    """Relative to the transaction's workspace, or absolute."""
    lines: Optional[Lines] = _wire("lines", dec=_lines, omit=True, default=None)
    """The lines it saw. Default: the whole file."""
    content: Optional[str] = _wire("content", omit=True, default=None)
    """The text it read. Default: the file as it is on disk now."""
    version_before: Optional[str] = _wire("versionBefore", omit=True, default=None)
    """Git blob id of the version it read. Default: computed from ``content``."""

    def to_json(self) -> Json:
        return {"kind": "read", **super().to_json()}


@dataclasses.dataclass
class WriteObservation(_Wire):
    """The agent changed a file. Give ``before`` when you can: it tells mascc which lines and symbols changed.

    ``created=True`` is the wire's ``before: null`` (the write created the file); ``deleted=True`` is ``after: null``
    (it deleted the file). Without ``after`` (and not deleted), mascc reads the file from disk."""

    path: str = _wire("path")
    before: Optional[str] = _wire("before", omit=True, default=None)
    after: Optional[str] = _wire("after", omit=True, default=None)
    created: bool = False
    deleted: bool = False
    lines: Optional[Lines] = _wire("lines", dec=_lines, omit=True, default=None)
    old_lines: Optional[Lines] = _wire("oldLines", dec=_lines, omit=True, default=None)
    version_before: Optional[str] = _wire("versionBefore", omit=True, default=None)
    version_after: Optional[str] = _wire("versionAfter", omit=True, default=None)
    tool: Optional[Tool] = _wire("tool", dec=_obj(Tool), omit=True, default=None)

    def to_json(self) -> Json:
        d = super().to_json()
        d.pop("created", None)
        d.pop("deleted", None)
        if self.created:
            d["before"] = None
        if self.deleted:
            d["after"] = None
        return {"kind": "write", **d}

    @classmethod
    def from_json(cls, d: Mapping[str, Any]) -> "WriteObservation":
        o = super().from_json({k: v for k, v in d.items() if k != "kind"})
        o.created = "before" in d and d["before"] is None
        o.deleted = "after" in d and d["after"] is None
        return o


@dataclasses.dataclass
class SearchObservation(_Wire):
    """The agent searched (grep, or a glob with ``glob=True``): at landing, mascc checks that the search would still
    find the same files."""

    pattern: str = _wire("pattern")
    matches: List[str] = _wire("matches", factory=list)
    path: Optional[str] = _wire("path", omit=True, default=None)
    glob: bool = _wire("glob", omit=True, default=False)

    def to_json(self) -> Json:
        return {"kind": "search", **super().to_json()}


Observation = Union[ReadObservation, WriteObservation, SearchObservation]


# ---------------------------------------------------------------- invalidations


@dataclasses.dataclass
class Source(_Wire):
    """Who made a change (each may be None)."""

    agent: Optional[str] = _wire("agent", default=None)
    workspace: Optional[str] = _wire("workspace", default=None)
    """Where the other work is: its workspace's locator (for ``git-worktree``, its root directory)."""


@dataclasses.dataclass
class InvalidatedRead(_Wire):
    """The read or call an invalidation invalidates, with the version read and the new version (git blob ids, or
    the target commit; None when unknown)."""

    path: str = _wire("path")
    symbol: Optional[str] = _wire("symbol")
    via: str = _wire("via")
    """``read`` (it read the file) or ``call`` (its code calls the changed symbol, in ``use_path``)."""
    lines: Optional[Lines] = _wire("lines", dec=_lines)
    use_path: Optional[str] = _wire("usePath", omit=True, default=None)
    version_read: Optional[str] = _wire("versionRead", default=None)
    version_now: Optional[str] = _wire("versionNow", default=None)


@dataclasses.dataclass
class Hunk(_Wire):
    """One hunk of another work's change, as a warning shows it."""

    path: str = _wire("path")
    header: str = _wire("header")
    """``@@ -5,1 +5,1 @@``."""
    lines: List[str] = _wire("lines", factory=list)
    """`` `` unchanged, ``-`` removed, ``+`` added."""


@dataclasses.dataclass
class EnvelopeWho(_Wire):
    """Who did a change. ``user`` is set when it is another user than this work's. ``host``: the host that continues
    the other work now (None for a released work); ``work``: its global id ``<host>:<id>``, the same on every host
    whose store has it (a work of another host: ``host`` is not this one's). Data only: no text names them."""

    agent: Optional[str] = _wire("agent", default=None)
    user: Optional[str] = _wire("user", default=None)
    workspace: Optional[str] = _wire("workspace", default=None)
    branch: Optional[str] = _wire("branch", default=None)
    host: Optional[str] = _wire("host", omit=True, default=None)
    work: Optional[str] = _wire("work", omit=True, default=None)


@dataclasses.dataclass
class EnvelopeWhy(_Wire):
    """Why: the other work's task and newest commit message."""

    task: Optional[str] = _wire("task", default=None)
    commit_message: Optional[str] = _wire("commitMessage", default=None)


@dataclasses.dataclass
class Touch(_Wire):
    """One of this work's reads or written lines that the change touches."""

    path: str = _wire("path")
    lines: Optional[Lines] = _wire("lines", dec=_lines, default=None)
    how: str = _wire("how", default="read")
    """``read``, ``wrote``, ``calls``; matched by name only: ``uses``, ``read-uses``, ``removes``."""
    word: Optional[str] = _wire("word", default=None)


@dataclasses.dataclass
class Order(_Wire):
    """Before or after this work's read and write, by store revision."""

    change: Optional[int] = _wire("change", default=None)
    read: Optional[int] = _wire("read", default=None)
    write: Optional[int] = _wire("write", default=None)
    relation: str = _wire("relation", default="none")
    """``after-write`` (what it built is stale), ``before-write``, ``after-read`` (what it looked at changed),
    ``before-read`` or ``none``."""


@dataclasses.dataclass
class Envelope(_Wire):
    """What a warning carries besides its text and its diff."""

    who: EnvelopeWho = _wire("who", dec=_obj(EnvelopeWho), factory=EnvelopeWho)
    why: EnvelopeWhy = _wire("why", dec=_obj(EnvelopeWhy), factory=EnvelopeWhy)
    state: Optional[str] = _wire("state", default=None)
    """``uncommitted``, ``committed``, ``landed`` or ``dropped``."""
    active: Optional[bool] = _wire("active", default=None)
    """The other agent is still working on it."""
    why_you: List[Touch] = _wire("whyYou", dec=_list(Touch), factory=list)
    order: Optional[Order] = _wire("order", dec=_obj(Order), default=None)
    merged: Optional[bool] = _wire("merged", default=None)
    """Already merged into this work's workspace."""
    blocks_landing: Optional[bool] = _wire("blocksLanding", default=None)
    """A landing of this work now would be rejected for it."""
    todo: Optional[str] = _wire("todo", default=None)
    not_on: Optional[str] = _wire("notOn", default=None)
    """News of another branch: the target the work is not on yet (``committed on feature/x, not on main``)."""


@dataclasses.dataclass
class WarningFilter(_Wire):
    """What a listener wants to hear about (the policy's ``signals.subscriptions`` fields): a warning matches when it
    matches every list that is not empty. ``paths``: workspace-relative globs; ``names``: words or symbols (any case);
    ``kinds``: finding ids and notice kinds. The coordinator applies it before it sends anything."""

    paths: List[str] = _wire("paths", factory=list)
    names: List[str] = _wire("names", factory=list)
    kinds: List[str] = _wire("kinds", factory=list)


@dataclasses.dataclass
class Warning(_Wire):
    """An invalidation: another transaction changed code this one read or calls."""

    kind: str = _wire("kind")
    """Usually ``stale_read`` or ``ww``; also the notification kinds ``checkpoint``, ``landing``, ``refresh``."""
    severity: str = _wire("severity")
    """``high``, ``medium``, ``low`` or ``info``."""
    path: Optional[str] = _wire("path")
    from_: Source = _wire("from", dec=_obj(Source))
    """Who made the change (the wire's ``from``)."""
    text: str = _wire("text")
    """The sentence the agent reads."""
    relevant: bool = _wire("relevant")
    created_at: int = _wire("createdAt")
    """ms since the epoch."""
    symbol: Optional[str] = _wire("symbol", omit=True, default=None)
    facet: Optional[str] = _wire("facet", omit=True, default=None)
    """What changed about ``symbol``: ``signature``, ``returns``, ``body`` or ``exports``."""
    read: Optional[InvalidatedRead] = _wire("read", dec=_obj(InvalidatedRead), omit=True, default=None)
    as_of: Optional[int] = _wire("asOf", omit=True, default=None)
    """The store revision it was delivered at."""
    envelope: Optional[Envelope] = _wire("envelope", dec=_obj(Envelope), omit=True, default=None)
    """What a diff cannot tell; None for a warning about this work's own state (a sync, a checkpoint, a landing)."""
    hunks: List[Hunk] = _wire("hunks", dec=_list(Hunk), factory=list)
    """The hunks of the change that concern this work (a warning judged by names)."""
    more_hunks: int = _wire("moreHunks", default=0)
    delivery: str = _wire("delivery", default="")
    """``interrupt``, ``digest`` or ``silent`` (the policy's ``signals.delivery``)."""


@dataclasses.dataclass
class Warnings(_Wire, Sequence[Warning]):
    """One delivery of invalidations, most severe first. A sequence of ``Warning``; ``more``: how many are left for
    the next delivery; ``as_of``: the store revision they were computed at."""

    warnings: List[Warning] = _wire("warnings", dec=_list(Warning), factory=list)
    more: int = _wire("more", default=0)
    as_of: Optional[int] = _wire("asOf", omit=True, default=None)
    held: Optional[str] = _wire("held", omit=True, default=None)
    """A last line about warnings held because the task's token budget (``signals.budget``) is used up."""
    no_commands: bool = _wire("noCommands", omit=True, default=False)
    """The agent's harness runs mascc (``automation.lander: harness``): the texts name no mascc command, and
    ``format`` adds none."""

    @overload
    def __getitem__(self, i: int) -> Warning: ...

    @overload
    def __getitem__(self, i: slice) -> Sequence[Warning]: ...

    def __getitem__(self, i: Union[int, slice]) -> Union[Warning, Sequence[Warning]]:
        return self.warnings[i]

    def __len__(self) -> int:
        return len(self.warnings)

    def __iter__(self) -> Iterator[Warning]:
        return iter(self.warnings)

    def __bool__(self) -> bool:
        return bool(self.warnings)


# ---------------------------------------------------------------- leases


@dataclasses.dataclass
class Lease(_Wire):
    """A transaction's store lease (store.md §5.2)."""

    state: str = _wire("state", dec=_enum(LeaseState))
    """A ``LeaseState``: ``active``, ``expired`` or ``none``."""
    expires_at: Optional[int] = _wire("expiresAt", default=None)
    """When it expires or expired, ms since the epoch; None: no lease yet."""
    renewed_at: Optional[int] = _wire("renewedAt", default=None)
    """The store revision of its last renewal."""


# ---------------------------------------------------------------- uncommitted reads


@dataclasses.dataclass
class PeerWork(_Wire):
    txn_id: Optional[int] = _wire("txnId")
    workspace: str = _wire("workspace")
    """Its workspace's locator."""
    branch: Optional[str] = _wire("branch")
    who: str = _wire("who")
    """For example ``alice (workspace wt-a, branch a)``."""


@dataclasses.dataclass
class Green(_Wire):
    """A peer's last passing test run, and whether it came after its last change."""

    at: int = _wire("at")
    command: Optional[str] = _wire("command")
    after_last_change: bool = _wire("afterLastChange")


@dataclasses.dataclass
class PeerVersion(_Wire):
    """One other transaction's version of the file or symbol."""

    work: PeerWork = _wire("work", dec=_obj(PeerWork))
    green: Optional[Green] = _wire("green", dec=_obj(Green))
    path: str = _wire("path")
    symbol: Optional[str] = _wire("symbol")
    state: Optional[str] = _wire("state")
    """``uncommitted``, ``committed, not landed``, or None."""
    changed_at: Optional[float] = _wire("changedAt")
    text: Optional[str] = _wire("text")
    """None: they deleted the file (or removed the symbol)."""
    lines: Optional[Lines] = _wire("lines", dec=_lines)
    file_text: Optional[str] = _wire("fileText")
    version: Optional[str] = _wire("version")
    renamed_from: Optional[str] = _wire("renamedFrom", omit=True, default=None)


@dataclasses.dataclass
class UncommittedRead(_Wire):
    """What ``read()`` found; ``text`` is what ``mascc diff --uncommitted <target>`` prints."""

    target: str = _wire("target")
    kind: str = _wire("kind")
    """``path`` or ``symbol``."""
    path: Optional[str] = _wire("path")
    peers: List[PeerVersion] = _wire("peers", dec=_list(PeerVersion), factory=list)
    text: str = _wire("text", default="")


# ---------------------------------------------------------------- sync


@dataclasses.dataclass
class LandedWork(_Wire):
    txn_id: int = _wire("txnId")
    agent: str = _wire("agent")
    files: List[str] = _wire("files", factory=list)


@dataclasses.dataclass
class AdaptNow(_Wire):
    sig: str = _wire("sig")
    returns: Optional[str] = _wire("returns", default=None)


@dataclasses.dataclass
class AdaptSite(_Wire):
    at: str = _wire("at")
    """``path:line``."""
    old: Optional[bool] = _wire("old", default=None)
    """It still uses the old version (None: can't tell)."""


@dataclasses.dataclass
class AdaptCaller(_Wire):
    path: str = _wire("path")
    line: int = _wire("line")
    text: str = _wire("text")


@dataclasses.dataclass
class AdaptItem(_Wire):
    """A changed symbol the work must adapt to."""

    symbol: str = _wire("symbol")
    path: str = _wire("path")
    change: str = _wire("change")
    now: Optional[AdaptNow] = _wire("now", dec=_obj(AdaptNow))
    sites: List[AdaptSite] = _wire("sites", dec=_list(AdaptSite), factory=list)
    callers: Optional[List[AdaptCaller]] = _wire("callers", dec=_list(AdaptCaller), omit=True, default=None)


@dataclasses.dataclass
class SyncMerged(_Wire):
    """``sync()`` merged the target into the workspace (``result == "merged"``)."""

    target: str = _wire("target")
    from_: str = _wire("from")
    head: str = _wire("head")
    tip: str = _wire("tip")
    fast_forward: bool = _wire("fastForward")
    files: List[str] = _wire("files", factory=list)
    landed: List[LandedWork] = _wire("landed", dec=_list(LandedWork), factory=list)
    adapt: List[AdaptItem] = _wire("adapt", dec=_list(AdaptItem), factory=list)
    text: str = _wire("text", default="")
    ms: int = _wire("ms", default=0)
    result: str = _wire("result", default="merged")


@dataclasses.dataclass
class SyncSkipped(_Wire):
    """``sync()`` did not merge (``result == "skipped"``); ``reason`` is a ``SyncSkipReason``."""

    reason: str = _wire("reason", dec=_enum(SyncSkipReason))
    target: Optional[str] = _wire("target")
    files: List[str] = _wire("files", factory=list)
    detail: str = _wire("detail", default="")
    text: Optional[str] = _wire("text", default=None)
    ms: int = _wire("ms", default=0)
    result: str = _wire("result", default="skipped")


SyncResult = Union[SyncMerged, SyncSkipped]


def sync_result_from_json(d: Mapping[str, Any]) -> SyncResult:
    """A ``SyncResult`` by its ``result`` field (anything but ``merged`` reads as ``SyncSkipped``)."""
    if d.get("result") == "merged":
        return SyncMerged.from_json(d)
    return SyncSkipped.from_json(d)


# ---------------------------------------------------------------- findings and landings


@dataclasses.dataclass
class FindingOther(_Wire):
    """The other party of a finding."""

    commits: Optional[List[str]] = _wire("commits", omit=True, default=None)
    txn_id: Optional[int] = _wire("txnId", omit=True, default=None)
    session_id: Optional[str] = _wire("sessionId", omit=True, default=None)
    workspace: Optional[str] = _wire("workspace", omit=True, default=None)
    """Where the other work is: its workspace's locator."""


@dataclasses.dataclass
class Caller(_Wire):
    """A line that calls a changed definition."""

    path: str = _wire("path")
    line: int = _wire("line")
    text: str = _wire("text")


@dataclasses.dataclass
class Finding(_Wire):
    """A finding as ``validate()`` and ``commit()`` report it (spec/findings.md, without ``callIds``)."""

    kind: str = _wire("kind")
    severity: str = _wire("severity")
    txn_id: int = _wire("txnId")
    path: Optional[str] = _wire("path")
    lines: Optional[Lines] = _wire("lines", dec=_lines)
    other_lines: Optional[Lines] = _wire("otherLines", dec=_lines)
    precision: str = _wire("precision")
    """``lines``, ``symbol``, ``file`` or ``unknown``."""
    live: bool = _wire("live")
    other: Optional[FindingOther] = _wire("other", dec=_obj(FindingOther))
    message: str = _wire("message")
    symbols: Optional[List[str]] = _wire("symbols", omit=True, default=None)
    def_path: Optional[str] = _wire("defPath", omit=True, default=None)
    callers: Optional[List[Caller]] = _wire("callers", dec=_list(Caller), omit=True, default=None)
    direction: Optional[str] = _wire("direction", omit=True, default=None)
    violation: Optional[str] = _wire("violation", omit=True, default=None)
    level: Optional[str] = _wire("level", omit=True, default=None)
    """``error`` or ``warn``, when a policy was applied."""
    diff: Optional[List[str]] = _wire("diff", omit=True, default=None)


@dataclasses.dataclass
class CheckRun(_Wire):
    """One landing check's run."""

    command: str = _wire("command")
    source: str = _wire("source")
    """``markers``, ``setup``, ``policy``, ``accumulated`` or ``accept``."""
    ok: bool = _wire("ok")
    code: Optional[int] = _wire("code")
    ms: int = _wire("ms")
    timed_out: bool = _wire("timedOut", omit=True, default=False)
    output: str = _wire("output", default="")


@dataclasses.dataclass
class Held(_Wire):
    """A checkpoint held back from a partial landing, and why."""

    commit: str = _wire("commit")
    subject: str = _wire("subject")
    why: str = _wire("why")


@dataclasses.dataclass
class ReadVersion(_Wire):
    lines_checked: int = _wire("linesChecked")
    uses: int = _wire("uses")


@dataclasses.dataclass
class PreparedInfo(_Wire):
    """The work was prepared: against which tip, and whether the target moved since."""

    base: Optional[str] = _wire("base")
    moved: bool = _wire("moved")


@dataclasses.dataclass
class AlreadyLanded(_Wire):
    """The work had landed already when a landing of it was asked for (spec/sdk.md "Landing work twice"): who landed
    it (``commit()``, ``mascc land``, or ``mascc's automatic landing (automation.landing: on-turn)``), when (epoch ms)
    and as which commit."""

    by: str = _wire("by")
    at: Optional[int] = _wire("at", default=None)
    commit: Optional[str] = _wire("commit", default=None)


@dataclasses.dataclass
class LandResult(_Wire):
    """What ``commit()`` did (``mascc land``'s result). A rejection is a result, not an exception."""

    txn_id: int = _wire("txnId")
    branch: Optional[str] = _wire("branch")
    target: str = _wire("target")
    result: str = _wire("result", dec=_enum(LandOutcome))
    """A ``LandOutcome``: ``landed``, ``rejected``, ``would-land``, ``deferred`` or ``partial``."""
    reason: Optional[str] = _wire("reason")
    summary: str = _wire("summary", default="")
    """One sentence a harness can show a person as it is: what happened, and for work that did not land, the main
    reason (the most severe blocking finding, else the first failed check, else ``reason``), with how many more."""
    blocking: List[Finding] = _wire("blocking", dec=_list(Finding), factory=list)
    below_threshold: int = _wire("belowThreshold", default=0)
    checks: List[CheckRun] = _wire("checks", dec=_list(CheckRun), factory=list)
    attempts: int = _wire("attempts", default=0)
    target_tip: Optional[str] = _wire("targetTip", default=None)
    candidate: Optional[str] = _wire("candidate", default=None)
    notified: int = _wire("notified", default=0)
    resolved: List[str] = _wire("resolved", factory=list)
    waits_for: List[int] = _wire("waitsFor", factory=list)
    reserved: List[str] = _wire("reserved", factory=list)
    landed_checkpoints: List[str] = _wire("landedCheckpoints", factory=list)
    held: List[Held] = _wire("held", dec=_list(Held), factory=list)
    validated_at: List[str] = _wire("validatedAt", factory=list)
    read_version: Optional[ReadVersion] = _wire("readVersion", dec=_obj(ReadVersion), omit=True, default=None)
    adopted: Optional[str] = _wire("adopted", omit=True, default=None)
    foreign_base: Any = _wire("foreignBase", omit=True, default=None)
    prepared: Optional[PreparedInfo] = _wire("prepared", dec=_obj(PreparedInfo), omit=True, default=None)
    unrecorded: Optional[List[str]] = _wire("unrecorded", omit=True, default=None)
    reads_recorded: Optional[bool] = _wire("readsRecorded", omit=True, default=None)
    """``False``: no hook and no observation saw this work; it was judged from its diff alone and stale reads were
    not checked. ``None``: its reads were recorded."""
    already_landed: Optional[AlreadyLanded] = _wire("alreadyLanded", dec=_obj(AlreadyLanded), omit=True, default=None)
    """Set when the work had landed already (another caller's landing, mascc's own automatic one at the end of a turn,
    or this call sent again after its connection was lost): ``result`` is ``landed``, and nothing was done now."""


@dataclasses.dataclass
class PrepareResult(_Wire):
    """What ``prepare()`` decided: the fields of ``mascc prepare --json``."""

    txn_id: int = _wire("txnId")
    prepared: bool = _wire("prepared")
    target: str = _wire("target")
    base: Optional[str] = _wire("base")
    """The target commit it was validated against."""
    summary: str = _wire("summary", default="")
    """One sentence to show a person as it is, as ``commit()``'s ``summary``: ready to land, or the main reason it is
    not (the most severe blocking finding), with how many more."""
    blocking: List[Finding] = _wire("blocking", dec=_list(Finding), factory=list)
    findings: List[Finding] = _wire("findings", dec=_list(Finding), factory=list)
    revision: Optional[int] = _wire("revision", omit=True, default=None)
    """The store revision after it: ``commit(expect={"targetTip": base, "revision": revision})`` lands only if
    nothing changed since."""
    reads_recorded: Optional[bool] = _wire("readsRecorded", omit=True, default=None)
    """``False``: judged from its diff alone (no hook and no observation saw it), stale reads not checked."""


@dataclasses.dataclass
class AbortResult(_Wire):
    """What ``abort()`` did."""

    txn_id: int = _wire("txnId")
    released: bool = _wire("released")
    """Its task's landing reservation was released."""
    readers_warned: List[int] = _wire("readersWarned", factory=list)


@dataclasses.dataclass
class ObserveResult(_Wire):
    """What ``observe()`` answered: the transaction's id, and the automatic sync it ran, if any."""

    txn: Optional[int] = _wire("txn", default=None)
    sync: Optional[SyncResult] = _wire("sync", dec=sync_result_from_json, omit=True, default=None)


# ---------------------------------------------------------------- the server's own answers


@dataclasses.dataclass
class TxnHandle(_Wire):
    """The handle ``begin`` answers: ``id`` is the workspace's open transaction (None until the first observation).
    A request names the transaction by these fields, so a handle is valid on any connection and after a server
    restart. ``workspace_id`` is the transaction's workspace (``Workspace.id``)."""

    workspace_id: str = _wire("workspaceId")
    session: str = _wire("session")
    id: Optional[int] = _wire("id", default=None)
    agent: Optional[str] = _wire("agent", default=None)
    task: Optional[str] = _wire("task", default=None)


_WORKSPACE_ID = re.compile(r"ws-[0-9a-fA-F]{16}")


def is_workspace_id(s: str) -> bool:
    """Is ``s`` a workspace id (``ws-`` and 16 hexadecimal digits)? Any other string given as a workspace is a path."""
    return _WORKSPACE_ID.fullmatch(s) is not None


@dataclasses.dataclass
class Workspace(_Wire):
    """A workspace: an isolated copy of the repository where one piece of work happens. Its kind is the only part of
    mascc that knows where it is and how to reach it. ``begin`` takes one (or its id, or a path)."""

    id: str = _wire("id")
    """Stable, unique across machines; never a path (``ws-`` and 16 hexadecimal digits)."""
    repository: str = _wire("repository")
    """The repository it is a copy of (the key of the repository's state directory)."""
    kind: str = _wire("kind")
    """``git-worktree`` (the only kind in this version); ``clone`` and ``sandbox`` later. An open set."""
    machine: str = _wire("machine")
    """The machine (or sandbox) it is on."""
    locator: str = _wire("locator")
    """Where it is, in its kind's terms: for ``git-worktree``, its root directory (absolute)."""


@dataclasses.dataclass
class Hello(_Wire):
    """What the server answered to ``Open``."""

    server: str = _wire("server")
    store: str = _wire("store")
    pid: int = _wire("pid")
    revision: int = _wire("revision", default=0)
    version: Optional[str] = _wire("version", omit=True, default=None)
    """mascc's version (``<major>.<minor>.<patch>``)."""


@dataclasses.dataclass
class LeaseGrant(_Wire):
    lease: int = _wire("lease")
    ttl: float = _wire("ttl")
    """Seconds."""
    session: str = _wire("session")


@dataclasses.dataclass
class LeaseKeepalive(_Wire):
    lease: int = _wire("lease")
    ttl: float = _wire("ttl")


@dataclasses.dataclass
class LeaseRevoke(_Wire):
    lease: int = _wire("lease")
    expired: List[int] = _wire("expired", factory=list)
    """The transactions the revocation expired."""


@dataclasses.dataclass
class ServerLease(_Wire):
    lease: int = _wire("lease")
    session: str = _wire("session")
    ttl: float = _wire("ttl")
    left: float = _wire("left")


@dataclasses.dataclass
class ServerStatus(_Wire):
    server: str = _wire("server")
    pid: int = _wire("pid")
    store: str = _wire("store")
    connections: int = _wire("connections", default=0)
    """Open connections on the server's socket (the same as ``grpc_connections``)."""
    hooks: int = _wire("hooks", default=0)
    """Hook events served."""
    watches: int = _wire("watches", default=0)
    events: int = _wire("events", default=0)
    """Events kept for watch."""
    compact_revision: int = _wire("compactRevision", default=0)
    leases: List[ServerLease] = _wire("leases", dec=_list(ServerLease), factory=list)
    version: Optional[str] = _wire("version", omit=True, default=None)
    grpc_calls: int = _wire("grpcCalls", default=0)
    """Calls served."""
    grpc_connections: int = _wire("grpcConnections", default=0)
    """Open connections on the server's socket (the same as ``connections``)."""


@dataclasses.dataclass
class WatchEvent(_Wire):
    """One event of a watch (spec/grpc.md "Watch"). Which fields are set depends on ``event``: ``invalidate``
    (``txn``, ``session``, ``notification``, ``kind``, ``severity``, ``path``, ``message``, ``source``), ``land``
    (``txn``, ``ts``, ``target``, ``commit``, ``detail``), ``sync`` (``txn``, ``ts``, ``skipped``, ``detail``), the
    other transaction events (``txn``, ``ts``, ``detail``), the lease events (``lease``, ``session``, ``ts``), and
    ``compacted`` (``compact_revision``). ``source`` of an ``invalidate`` event is ``{"txn": <the transaction whose
    change it is about>}``."""

    event: str = _wire("event")
    revision: int = _wire("revision", default=0)
    watch: Optional[str] = _wire("watch", omit=True, default=None)
    txn: Optional[int] = _wire("txn", omit=True, default=None)
    session: Optional[str] = _wire("session", omit=True, default=None)
    ts: Optional[int] = _wire("ts", omit=True, default=None)
    notification: Optional[int] = _wire("notification", omit=True, default=None)
    kind: Optional[str] = _wire("kind", omit=True, default=None)
    severity: Optional[str] = _wire("severity", omit=True, default=None)
    path: Optional[str] = _wire("path", omit=True, default=None)
    message: Optional[str] = _wire("message", omit=True, default=None)
    source: Optional[Dict[str, Any]] = _wire("source", omit=True, default=None)
    target: Optional[str] = _wire("target", omit=True, default=None)
    commit: Optional[str] = _wire("commit", omit=True, default=None)
    skipped: Optional[bool] = _wire("skipped", omit=True, default=None)
    detail: Any = _wire("detail", omit=True, default=None)
    lease: Optional[int] = _wire("lease", omit=True, default=None)
    compact_revision: Optional[int] = _wire("compactRevision", omit=True, default=None)


@dataclasses.dataclass
class HookResult:
    """What a hook event answered through the server (``Mascc.hook``): what ``mascc hook`` would print."""

    exit: int
    stdout: str
    stderr: str
    output: Optional[Dict[str, Any]] = None
    """``stdout`` as JSON (``hookSpecificOutput.additionalContext``, a deny), or ``None``."""


@dataclasses.dataclass
class PolicyReload(_Wire):
    """What ``reload_policy()`` found: the repository's policy files read now, compared with the policy mascc last
    recorded (spec/sdk.md ``reloadPolicy``)."""

    changed: bool = _wire("changed")
    """This call found and recorded a change (a ``policy`` event at ``revision``); ``False`` when nothing changed, or
    when the server's tick saw it first."""
    keys: List[str] = _wire("keys", factory=list)
    """What changed, two levels deep (``profile``, ``signals.events``, ``automation.landing``, ``isolation`` ...)."""
    at_once: List[str] = _wire("atOnce", factory=list)
    """Of these, what applies at once (to work in progress too)."""
    new_work: List[str] = _wire("newWork", factory=list)
    """And what applies to new work only (the isolation level, where new workspaces go)."""
    summary: str = _wire("summary", default="")
    """One sentence: what changed and when it applies, or that nothing did."""
    profile: str = _wire("profile", default="awareness")
    policy: Dict[str, Any] = _wire("policy", factory=dict)
    """The effective policy, as ``mascc policy show --json`` prints it."""
    before: Dict[str, Any] = _wire("before", factory=dict)
    after: Dict[str, Any] = _wire("after", factory=dict)
    """The changed keys' values before and after."""
    revision: int = _wire("revision", default=0)
