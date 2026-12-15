"""The types and errors without a server: the wire names, unknown fields kept, observations' JSON (the Rust SDK's
shapes: crates/stig/sdk lib.rs `observations_have_the_typescript_json_shape`), Warnings as a sequence, format, how begin names a workspace."""

from __future__ import annotations

import dataclasses
import os
from pathlib import Path

import mascc
from mascc import _protocol as P


def test_observations_have_the_wire_shape() -> None:
    created = mascc.WriteObservation("a.py", created=True, after="x\n")
    assert created.to_json() == {"kind": "write", "path": "a.py", "before": None, "after": "x\n"}
    back = mascc.WriteObservation.from_json(created.to_json())
    assert back.created and not back.deleted and back.before is None and back.after == "x\n"
    disk = mascc.WriteObservation.from_json({"kind": "write", "path": "a.py", "after": None})
    assert disk.deleted and not disk.created
    assert mascc.ReadObservation("a.py", lines=(1, 3)).to_json() == {"kind": "read", "path": "a.py", "lines": [1, 3]}
    assert mascc.ReadObservation.from_json({"kind": "read", "path": "a.py", "lines": [1, 3]}).lines == (1, 3)
    edit = mascc.WriteObservation("a.py", before="a", after="b", old_lines=(1, 1), version_before="v1", tool=mascc.Tool("Edit", {"x": 1}))
    assert edit.to_json() == {
        "kind": "write", "path": "a.py", "before": "a", "after": "b", "oldLines": [1, 1], "versionBefore": "v1",
        "tool": {"name": "Edit", "input": {"x": 1}},
    }
    assert mascc.SearchObservation("foo", ["a.py"]).to_json() == {"kind": "search", "pattern": "foo", "matches": ["a.py"]}
    assert mascc.SearchObservation("*.py", [], glob=True).to_json()["glob"] is True
    assert P.observation_json({"kind": "read", "path": "x"}) == {"kind": "read", "path": "x"}


def test_unknown_fields_are_kept_and_missing_ones_are_none() -> None:
    w = {
        "kind": "stale_read", "severity": "high", "path": "a.py", "from": {"agent": "alice", "workspace": "/w", "host": "h1"},
        "text": "t", "relevant": True, "createdAt": 5, "asOf": 9, "newField": [1],
        "read": {"path": "a.py", "symbol": None, "via": "read", "lines": [1, 2], "versionRead": "x", "versionNow": None},
    }
    x = mascc.Warning.from_json(w)
    assert x.from_.agent == "alice" and x.from_.extra == {"host": "h1"} and x.created_at == 5 and x.as_of == 9
    assert x.read is not None and x.read.lines == (1, 2) and x.read.version_read == "x"
    assert x.extra == {"newField": [1]}
    # The fields every warning has on the wire (as the Rust and TypeScript SDKs write them) are written even when empty.
    assert x.hunks == [] and x.more_hunks == 0 and x.delivery == "" and x.envelope is None
    assert x.to_json() == {**w, "hunks": [], "moreHunks": 0, "delivery": ""}
    ws = mascc.Warnings.from_json({"warnings": [w], "more": 2, "asOf": 9})
    assert len(ws) == 1 and ws[0] == x and list(ws) == [x] and bool(ws) and ws.more == 2
    partial = mascc.LandResult.from_json({"txnId": 1, "result": "teleported", "target": "main"})
    assert partial.result == "teleported" and partial.branch is None and partial.blocking == []
    assert mascc.LandResult.from_json({"txnId": 1, "result": "would-land"}).result is mascc.LandOutcome.WOULD_LAND
    assert mascc.Lease.from_json({"state": "active", "expiresAt": 1, "renewedAt": 2}).state == "active"
    s = mascc.sync_result_from_json({"result": "skipped", "reason": "no_change", "target": "main", "files": [], "detail": "", "text": None, "ms": 1})
    assert isinstance(s, mascc.SyncSkipped) and s.reason is mascc.SyncSkipReason.NO_CHANGE
    m = mascc.sync_result_from_json({"result": "merged", "target": "main", "from": "a", "head": "h", "tip": "t", "fastForward": True,
                                     "files": ["x"], "landed": [{"txnId": 1, "agent": "a", "files": ["x"]}], "adapt": [], "text": "", "ms": 2})
    assert isinstance(m, mascc.SyncMerged) and m.from_ == "a" and m.landed[0].txn_id == 1 and m.to_json()["fastForward"] is True


def test_errors_from_the_wire() -> None:
    e = mascc.error_from_wire({"code": "conflict", "message": "main moved", "target": "main", "targetTip": "abc", "revision": 7})
    assert isinstance(e, mascc.ConflictError) and e.target_tip == "abc" and e.revision == 7 and str(e) == "main moved"
    assert isinstance(mascc.error_from_wire({"code": "policy", "message": "bad"}), mascc.PolicyError)
    c = mascc.error_from_wire({"code": "compacted", "message": "m", "compactRevision": 4})
    assert isinstance(c, mascc.CompactedError) and c.compact_revision == 4
    n = mascc.error_from_wire({"code": "no-target", "message": "m"})
    assert n.code is mascc.ErrorCode.NO_TARGET and n.code == "no-target"
    future = mascc.error_from_wire({"code": "brand-new", "message": "m", "x": 1})
    assert future.code == "brand-new" and future.details == {"x": 1}
    assert [c.value for c in mascc.ErrorCode][:8] == [
        "not-a-repository", "not-enabled", "not-a-workspace", "no-target", "no-transaction", "closed", "uncommitted-off", "unsupported",
    ]


def test_format_is_the_hooks_block() -> None:
    def w(kind: str, text: str) -> mascc.Warning:
        return mascc.Warning(kind=kind, severity="high", path="a.py", from_=mascc.Source(), text=text, relevant=True, created_at=0)

    out = mascc.format_warnings(mascc.Warnings([w("stale_read", "one\n  detail"), w("landing", "two")], more=3))
    assert out == (
        "[mascc] 2 warnings about parallel work in this repository:\n"
        "- [high] one [stale_read]\n  detail\n"
        "- [high] two\n"
        "- …and 3 more (run `mascc check --live` in this workspace to see all)."
    )
    # automation.lander harness (no_commands): no line tells the agent to run a mascc command.
    hunk = mascc.Hunk(path="a.py", header="@@ -1 +1 @@", lines=["-a", "+b"])
    cut = dataclasses.replace(w("stale_read", "one"), hunks=[hunk], more_hunks=2)
    out = mascc.format_warnings(mascc.Warnings([cut], more=3, no_commands=True))
    assert "`mascc " not in out, out
    assert out.endswith("  2 more hunks in this change.\n- …and 3 more."), out
    assert mascc.Warnings.from_json({"warnings": [], "noCommands": True}).no_commands


def test_the_envelope_of_a_match_by_name_says_it_may_concern_the_agent() -> None:
    from mascc._format import envelope_text

    order = mascc.Order(change=9, write=7, relation="after-write")
    by_name = mascc.Envelope(state="uncommitted", why_you=[mascc.Touch(path="README.md", lines=(5, 5), how="uses", word="#install")], order=order)
    lines = mascc.Envelope(state="uncommitted", why_you=[mascc.Touch(path="README.md", lines=(5, 5), how="wrote")], order=order)
    assert envelope_text(by_name, "x")[1] == "  For you: It may concern you: a name matches, mascc did not check more."
    # Not landed: nothing the agent built on changed; the two meet when both land. Stale only once it landed.
    assert envelope_text(lines, "x")[1] == "  For you: Your change to README.md line 5 and theirs will be combined when both land; check they fit together."
    # The same lines changed by both (the text says so): they conflict rather than combine.
    same = "x: bob changed line 5. Whoever integrates second will have to resolve a conflict there; keep your change minimal, or coordinate."
    assert envelope_text(lines, same)[1] == "  For you: Your change to README.md line 5 and theirs overlap: they conflict when the second of you lands."
    landed = dataclasses.replace(lines, state="landed", merged=False, blocks_landing=False)
    assert envelope_text(landed, "x")[1].startswith("  For you: It came after your write of README.md line 5: what you built is stale.")
    read = dataclasses.replace(lines, why_you=[mascc.Touch(path="README.md", lines=(5, 5), how="read")], order=mascc.Order(change=9, read=7, relation="after-read"))
    assert envelope_text(read, "x")[1] == "  For you: What you read in README.md line 5 does not have their change: they have not landed it."
    assert envelope_text(mascc.Envelope(state="uncommitted"), "x") == ["  Their work: uncommitted.", "  For you: Nothing is decided until one of you lands."]



def test_the_envelope_names_the_other_works_host_and_global_id_only_when_set() -> None:
    who = {"agent": "alice", "user": None, "workspace": "attempt", "branch": None, "host": "ha", "work": "ha:7"}
    e = mascc.Envelope.from_json({"who": who})
    assert e.who.host == "ha" and e.who.work == "ha:7" and e.to_json()["who"] == who
    # Unset (an older server, a warning with no work): left out, as the Rust SDK writes it.
    local = mascc.EnvelopeWho.from_json({"agent": "alice"})
    assert local.host is None and local.work is None and "host" not in local.to_json() and "work" not in local.to_json()


def test_the_envelope_of_news_from_another_branch_names_the_target_it_is_not_on() -> None:
    from mascc._format import envelope_text

    e = mascc.Envelope.from_json({"who": {"user": "Alice", "branch": "feature/alice"}, "why": {"commitMessage": "h0 takes y"}, "state": "committed", "notOn": "main"})
    assert e.not_on == "main" and e.to_json()["notOn"] == "main"
    assert envelope_text(e, "x")[0] == '  Their work: user Alice; last commit "h0 takes y"; committed on feature/alice, not on main.'
    assert mascc.Envelope.from_json({"state": "committed"}).not_on is None

def test_commit_fields() -> None:
    f = P.commit_fields("main", True, True, ["make test"], 2, True, {"target_tip": "abc", "revision": 3})
    assert f == {"target": "main", "force": True, "dryRun": True, "accept": ["make test"], "maxAttempts": 2, "noDefer": True,
                 "expect": {"targetTip": "abc", "revision": 3}}
    assert P.commit_fields(None, False, False, None, None, False, None) == {}


def test_begin_names_a_workspace_by_id_or_by_path() -> None:
    ws = mascc.Workspace(id="ws-0123456789abcdef", repository="r", kind="git-worktree", machine="m", locator="/w")
    assert mascc.Workspace.from_json(ws.to_json()) == ws
    assert ws.to_json() == {"id": "ws-0123456789abcdef", "repository": "r", "kind": "git-worktree", "machine": "m", "locator": "/w"}
    assert mascc.is_workspace_id("ws-0123456789abcdef") and mascc.is_workspace_id("ws-0123456789ABCDEF")
    assert not any(mascc.is_workspace_id(s) for s in ("ws-0123", "ws-0123456789abcdeg", "ws-0123456789abcdef0", "wt-a", "/w"))
    by_ws = P.begin_request(ws, "alice", None, None)
    assert by_ws.WhichOneof("where") == "workspace_id" and by_ws.workspace_id == ws.id and by_ws.agent == "alice"
    by_id = P.begin_request("ws-0123456789abcdef", None, "t", "s")
    assert by_id.WhichOneof("where") == "workspace_id" and by_id.workspace_id == ws.id and by_id.task == "t" and by_id.session == "s"
    by_path = P.begin_request("wt-a", None, None, None)
    assert by_path.WhichOneof("where") == "locate" and by_path.locate.kind == "git-worktree"
    assert by_path.locate.locator == os.path.abspath("wt-a") and not by_path.HasField("session")
    assert P.begin_request(Path("/tmp/x"), None, None, None).locate.locator == "/tmp/x"
    h = mascc.TxnHandle(workspace_id=ws.id, session="s", id=3)
    assert P.handle_message(h).workspace_id == ws.id and P.handle_message(h).id == 3
    assert h.to_json() == {"workspaceId": ws.id, "session": "s", "id": 3, "agent": None, "task": None}
    r = P.register_workspace_request("git-worktree", "wt-a", "owner-1")
    assert r.workspace.locator == os.path.abspath("wt-a") and r.owner == "owner-1"
    other = P.register_workspace_request("sandbox", "box-7", None)
    assert other.workspace.locator == "box-7" and not other.HasField("owner")
