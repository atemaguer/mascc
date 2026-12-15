"""Typed dictionaries for the state RPC. Additional wire fields are retained."""
from typing import Any, List, Optional, TypedDict


class StateWork(TypedDict, total=False):
    txn: Optional[int]
    session: Optional[str]
    agent: Optional[str]
    owner: Optional[str]
    branch: Optional[str]
    workspace: Optional[str]
    workspaceName: Optional[str]
    task: Optional[str]
    published: Optional[bool]
    summary: Optional[str]


class StateBehind(TypedDict, total=False):
    count: int
    by: List[str]
    commits: List[Any]


class StateAhead(TypedDict, total=False):
    count: int
    commits: List[Any]
    fileCount: int
    files: List[str]
    uncommitted: Optional[Any]


class StateFits(TypedDict, total=False):
    clean: bool
    units: List[Any]
    at: Any


class StateLanding(TypedDict, total=False):
    status: str
    sentence: Optional[str]
    commit: Optional[str]
    at: Optional[int]
    since: Optional[int]


class StateLander(TypedDict, total=False):
    by: str
    when: Optional[str]
    policy: Optional[str]
    how: Optional[str]


class StateAsOf(TypedDict, total=False):
    revision: Optional[int]
    fetchedAt: Optional[int]


class _Visibility(TypedDict, total=False):
    private: List[str]


class WorkState(_Visibility):
    level: str
    work: StateWork
    status: Optional[str]
    target: Optional[str]
    head: Optional[str]
    targetTip: Optional[str]
    behind: Optional[StateBehind]
    ahead: Optional[StateAhead]
    fits: Optional[StateFits]
    landing: StateLanding
    lander: StateLander
    asOf: StateAsOf
    unknown: List[str]
