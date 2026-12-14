"""The event stream (spec/grpc.md "Events", spec/sdk.md "Events"): ``m.events()`` as an iterator (replay from a
revision, then live, in order), ``m.on("landed", fn)``, an unknown kind refused; and the asyncio form."""

from __future__ import annotations

import asyncio
import threading
from typing import Any, Dict, List

import pytest

import mascc
from conftest import Sandbox
from helpers import commit_all, edit_foo, read_app, wait_for
from mascc.aio import open_async


def take(st: Any, n: int, timeout: float = 10.0) -> List[Dict[str, Any]]:
    out: List[Dict[str, Any]] = []
    while len(out) < n:
        e = st.get(timeout)
        if e is None:
            break
        out.append(e)
    return out


def test_events_two_works_in_order_replayed_from_a_revision_then_live(sb: Sandbox) -> None:
    with mascc.open(sb.main) as m:
        alice = m.begin(sb.wt("a"), agent="alice", session="s-alice")
        bob = m.begin(sb.wt("b"), agent="bob", session="s-bob")
        bob.observe(read_app(sb))
        mid = m.revision()
        alice.observe(edit_foo(sb))
        with m.events(since=0, coalesce_ms=0) as st:
            got = take(st, 4)
        assert [(e["kind"], e["work"]["agent"]) for e in got] == [("begun", "bob"), ("read", "bob"), ("begun", "alice"), ("wrote", "alice")]
        assert all(a["revision"] <= b["revision"] for a, b in zip(got, got[1:]))
        assert got[3]["files"][0]["path"] == "src/app.py" and got[3]["work"]["session"] == "s-alice"
        with m.events(since=mid, kinds=["wrote", "read"]) as st:
            replay = take(st, 1)
            assert [e["kind"] for e in replay] == ["wrote"] and replay[0]["revision"] > mid
            bob.observe(mascc.ReadObservation("README.md", content=sb.read(sb.wt("b"), "README.md")))
            live = take(st, 1)
            assert [e["kind"] for e in live] == ["read"]
            assert st.revision == live[0]["revision"], "where to resume"


def test_on_landed_hears_a_landing_with_its_summary(sb: Sandbox) -> None:
    with mascc.open(sb.main) as m:
        got: List[Dict[str, Any]] = []
        lock = threading.Lock()

        def heard(e: Dict[str, Any]) -> None:
            with lock:
                got.append(e)

        h = m.on("landed", heard)
        m.on("landing", heard)
        a = m.begin(sb.wt("a"), agent="alice")
        a.observe(edit_foo(sb, "def foo(a, b=0):"))
        commit_all(sb.wt("a"), "foo takes b")
        r = a.commit()
        assert r.result == mascc.LandOutcome.LANDED
        wait_for(lambda: len(got) >= 2, what="the landing's events")
        assert sorted(e["kind"] for e in got) == ["landed", "landing"]
        landed = next(e for e in got if e["kind"] == "landed")
        assert landed["summary"] == r.summary and landed["files"] == ["src/app.py"]
        assert m.off(h)


def test_also_is_every_default_kind_and_the_opt_in_one(sb: Sandbox) -> None:
    """``also``: the stream that names no kinds is the measure, so the test lists no default kind."""
    with mascc.open(sb.main) as m:
        a = m.begin(sb.wt("a"), agent="alice")
        a.observe(edit_foo(sb, "def foo(a, b=0):"))
        commit_all(sb.wt("a"), "foo takes b")
        assert a.commit().result == mascc.LandOutcome.LANDED

        def key(es: List[Dict[str, Any]]) -> List[Any]:
            return [(e["revision"], e["kind"]) for e in es]

        with m.events(since=0, coalesce_ms=0) as st:
            plain = take(st, 1000, 1.5)
        with m.events(since=0, coalesce_ms=0, also=["state"]) as st:
            more = take(st, 1000, 1.5)
        assert len({e["kind"] for e in plain}) >= 3 and "state" not in {e["kind"] for e in plain}, key(plain)
        assert any(e["kind"] == "state" for e in more), key(more)
        assert key([e for e in more if e["kind"] != "state"]) == key(plain)
        with pytest.raises(mascc.MasccError) as e:
            m.events(also=["exploded"]).get(10)
        assert e.value.code == "invalid"


def test_an_unknown_kind_is_refused(sb: Sandbox) -> None:
    with mascc.open(sb.main) as m:
        with pytest.raises(mascc.MasccError) as e:
            m.on("exploded", lambda _e: None)
        assert e.value.code == "invalid"
        st = m.events(kinds=["exploded"])
        with pytest.raises(mascc.MasccError) as e2:
            st.get(10)
        assert e2.value.code == "invalid"


def test_async_events(sb: Sandbox) -> None:
    async def main() -> None:
        async with await open_async(sb.main) as m:
            a = await m.begin(sb.wt("a"), agent="alice")
            await a.observe(edit_foo(sb))
            st = m.events(since=0)
            got = [await st.get(10), await st.get(10)]
            st.close()
            assert [e["kind"] for e in got if e] == ["begun", "wrote"]

    asyncio.run(main())


def test_reload_policy_says_what_changed_once_and_the_stream_tells_it(sb: Sandbox) -> None:
    import json
    import pathlib

    local = pathlib.Path(sb.state_dir) / "policy.json"
    local.write_text(json.dumps({"version": 1, "profile": "isolation"}))
    with mascc.open(sb.main) as m:
        m.reload_policy()  # what mascc saw first (or the server's tick already did)
        since = m.revision()
        local.write_text(json.dumps({"version": 1, "profile": "awareness"}))
        r = m.reload_policy()
        assert r.profile == "awareness"
        if r.changed:
            assert "signals.events" in r.at_once and r.summary.startswith("The policy changed from the isolation profile")
        with m.events(since=since, kinds=["policy"]) as st:
            got = take(st, 1)
        assert [e["kind"] for e in got] == ["policy"] and got[0]["work"] is None
        assert "signals.events" in got[0]["atOnce"] and got[0]["profile"] == "awareness"
        again = m.reload_policy()
        assert not again.changed and again.keys == []
