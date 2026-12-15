"""mascc (Multi-agent System Concurrency and Coordination) for Python.

Use the board to exchange messages and coordinate tasks without Git.
This example posts to an existing channel on a running board server.

    from mascc import board

    async with board.connect("unix:/path/to/board.sock") as b:
        await b.items.post("reports", "The sales figures are ready for review.")

Use stig to track changes to shared files in Git workspaces.

    import mascc

    with mascc.open("/path/to/repo") as m:
        txn = m.begin("/path/to/repo-wt-a", agent="writer")
        txn.observe(mascc.ReadObservation("sales.csv"))
        print(m.format(txn.invalidations()))

The asyncio API for stig is ``mascc.aio`` (``await mascc.aio.open_async(...)``).

The two are separate: ``import mascc.board`` loads nothing of stig (no repository, state directory or
``mascc.v1``), and stig loads nothing of the board. So this module imports its stig names lazily, on first
use (PEP 562): ``mascc.open``, ``from mascc import Mascc`` and ``from mascc import *`` work as before.
"""

from __future__ import annotations

import importlib
from typing import TYPE_CHECKING, Any, Dict, List

from ._version import VERSION as __version__

if TYPE_CHECKING:  # the names as the type checker sees them; at run time they are loaded by __getattr__
    from ._events import EVENT_KINDS, AsyncEventStream, EventStream, event_json
    from ._format import format_warnings
    from .client import Mascc, Options, Transaction, Workspaces, open
    from .errors import CompactedError, ConflictError, ErrorCode, MasccConnectionError, MasccError, PolicyError, error_from_wire
    from .types import *  # noqa: F401,F403

# Each stig name and the module it comes from (the names of .types are found in its __all__).
_NAMES: Dict[str, str] = {
    "open": ".client",
    "Mascc": ".client",
    "Transaction": ".client",
    "Workspaces": ".client",
    "Options": ".client",
    "format_warnings": "._format",
    "EventStream": "._events",
    "AsyncEventStream": "._events",
    "EVENT_KINDS": "._events",
    "event_json": "._events",
    "ErrorCode": ".errors",
    "MasccError": ".errors",
    "PolicyError": ".errors",
    "ConflictError": ".errors",
    "CompactedError": ".errors",
    "MasccConnectionError": ".errors",
    "error_from_wire": ".errors",
}


def _all() -> List[str]:
    from .types import __all__ as types_all

    return ["__version__", *_NAMES, *types_all]


# Submodules that `import mascc` used to load, still reachable as attributes (``mascc.types``, ``mascc.errors``), and ``board``.
_MODULES = frozenset(["types", "errors", "client", "aio", "board"])


def __getattr__(name: str) -> Any:
    if name in _MODULES:
        return importlib.import_module("." + name, __name__)
    if name == "__all__":
        value: Any = _all()
    elif name in _NAMES:
        value = getattr(importlib.import_module(_NAMES[name], __name__), name)
    else:
        types = importlib.import_module(".types", __name__)
        if name not in types.__all__:
            raise AttributeError(f"module {__name__!r} has no attribute {name!r}")
        value = getattr(types, name)
    globals()[name] = value
    return value


def __dir__() -> List[str]:
    return sorted(set(globals()) | set(_all()) | {"board", "aio"})
