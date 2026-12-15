"""Work state (spec/sdk.md ``state``): ``m.state()`` through the ``State`` call, and the opt-in ``state``
event heard with ``m.on("state", fn)``; and the asyncio form."""

from __future__ import annotations

import asyncio
import threading
from typing import Any, Dict, List

import pytest

import mascc
from conftest import Sandbox
from helpers import commit_all, edit_foo, wait_for
from mascc.aio import open_async


def test_state_of_two_works_and_its_event(sb: Sandbox) -> None:
    with mascc.open(sb.main) as m:
        a = m.begin(sb.wt("a"), agent="alice")
        b = m.begin(sb.wt("b"), agent="bob")
        b.observe(mascc.ReadObservation("README.md", content=sb.read(sb.wt("b"), "README.md")))
        heard: List[Dict[str, Any]] = []
        lock = threading.Lock()

        def on_state(e: Dict[str, Any]) -> None:
            with lock:
                heard.append(e)

        h = m.on("state", on_state)
        s = m.state(work="b")
        assert len(s) == 1 and s[0]["level"] == "inner", s
        assert s[0]["work"]["agent"] == "bob" and s[0]["behind"]["count"] == 0, s

        a.observe(edit_foo(sb, "def foo(a, b=0):"))
        commit_all(sb.wt("a"), "foo takes b")
        r = a.commit()
        assert r.result == mascc.LandOutcome.LANDED, r

        s = m.state(work="b")
        behind = s[0]["behind"]
        assert isinstance(behind["count"], int) and behind["count"] >= 1, s
        assert behind["commits"][0]["landing"]["sentence"] == "The changes landed in main.", s

        # Every open work, without naming one: alice's landed, bob's is open.
        every = m.state()
        assert [x["work"]["agent"] for x in every] == ["bob"], every

        with pytest.raises(mascc.MasccError) as e:
            m.state(level="sideways")
        assert e.value.code == "invalid"

        def bobs() -> List[Dict[str, Any]]:
            with lock:
                return [x for x in heard if (x.get("work") or {}).get("agent") == "bob" and x["state"]["behind"]["count"] >= 1]

        wait_for(lambda: bool(bobs()), what="a state event of bob's work after alice's landing")
        ev = bobs()[0]
        assert ev["kind"] == "state" and ev["state"]["level"] == "inner"
        assert ev["state"]["work"]["agent"] == "bob"
        assert m.off(h)


def test_a_subscription_with_no_kinds_gets_no_state_events(sb: Sandbox) -> None:
    with mascc.open(sb.main) as m:
        since = m.revision()
        a = m.begin(sb.wt("a"), agent="alice")
        a.observe(edit_foo(sb, "def foo(a, b=0):"))
        commit_all(sb.wt("a"), "foo takes b")
        assert a.commit().result == mascc.LandOutcome.LANDED
        with m.events(since=since, kinds=["state"]) as st:
            first = st.get(10)
        assert first is not None and first["kind"] == "state", first
        # The target moved: a target-moved event (opt-in too), with the landing's sentence and whole numbers.
        with m.events(since=since, kinds=["target-moved"]) as st:
            moved = st.get(10)
        assert moved is not None and moved["kind"] == "target-moved" and moved["work"] is None, moved
        assert moved["target"] == "main" and moved["sentence"] == "The changes landed in main.", moved
        assert moved["commits"] == 1 and isinstance(moved["commits"], int), moved
        with m.events(since=since) as st:
            kinds = []
            while True:
                e = st.get(1)
                if e is None:
                    break
                kinds.append(e["kind"])
        assert "landed" in kinds and "state" not in kinds and "target-moved" not in kinds, kinds


def test_async_state(sb: Sandbox) -> None:
    async def main() -> None:
        async with await open_async(sb.main) as m:
            b = await m.begin(sb.wt("b"), agent="bob")
            await b.observe(mascc.ReadObservation("README.md", content=sb.read(sb.wt("b"), "README.md")))
            s = await m.state(work="b")
            assert len(s) == 1 and s[0]["work"]["agent"] == "bob" and s[0]["behind"]["count"] == 0, s
            assert s[0]["landing"]["status"] == "none", s
            with pytest.raises(mascc.MasccError) as e:
                await m.state(level="sideways")
            assert e.value.code == "invalid"

    asyncio.run(main())


def test_state_preserves_an_older_revision_and_future_fields() -> None:
    from pathlib import Path

    from google.protobuf.json_format import Parse
    from mascc._protocol import decode_state
    from mascc.v1.mascc_pb2 import StateResponse

    fixture = Path(__file__).resolve().parents[3] / "crates/conformance/fixtures/state-forward.json"
    response = StateResponse()
    Parse(fixture.read_text(), response.states.add())
    row, = decode_state(response)
    assert row["asOf"]["revision"] == 7
    assert row["behind"] is None and row["work"]["txn"] is None
    assert row["private"] == ["ahead", "fits"]
    assert row["landing"]["status"] == "future-status"
    assert dict(row["landing"])["futureDetail"] is True
    assert dict(row)["futureField"] == "preserved"
