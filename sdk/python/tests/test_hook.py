"""The hook through the running server (``Mascc.hook``, the gRPC ``Hook`` call): one server takes the hook events of
several agents and users, each with its own identity in the request."""

from __future__ import annotations

from pathlib import Path
from typing import Any, Dict

import mascc
from conftest import Sandbox

APP = "def foo(a):\n    return a\n\n\ndef bar():\n    return foo(1)\n"
_n = [0]


def _payload(event: str, session: str, cwd: Path, tool: str, tool_input: Dict[str, Any], tid: str) -> Dict[str, Any]:
    p: Dict[str, Any] = {"hook_event_name": event, "session_id": session, "cwd": str(cwd), "transcript_path": f"{cwd}/.t.jsonl", "permission_mode": "default", "tool_name": tool, "tool_input": tool_input, "tool_use_id": tid}
    if event == "PostToolUse":
        p["tool_response"] = {"success": True}
    return p


def _call(m: mascc.Mascc, session: str, cwd: Path, agent: str, owner: str, tool: str, tool_input: Dict[str, Any], run: Any = None) -> str:
    _n[0] += 1
    tid = f"toolu_py_{_n[0]}"
    out = []
    for event in ("PreToolUse", "PostToolUse"):
        if event == "PostToolUse" and run:
            run()
        r = m.hook(_payload(event, session, cwd, tool, tool_input, tid), agent=agent, owner=owner)
        assert r.exit == 0, r.stderr
        out.append(str(((r.output or {}).get("hookSpecificOutput") or {}).get("additionalContext") or ""))
    return "".join(out)


def test_one_server_runs_the_hooks_of_two_agents_with_their_own_identity(sb: Sandbox) -> None:
    sb.write(sb.wt("a"), "src/app.py", APP)
    with mascc.open(sb.main) as m:
        a, b = sb.wt("a"), sb.wt("b")
        before = m.status().hooks
        _call(m, "py-alice", a, "alice-agent", "alice", "Read", {"file_path": str(a / "src/app.py")})
        _call(m, "py-bob", b, "bob-agent", "bob", "Read", {"file_path": str(b / "src/app.py")})
        _call(m, "py-bob", b, "bob-agent", "bob", "Edit", {"file_path": str(b / "src/app.py"), "old_string": "def foo(a):", "new_string": "def foo(a, b):"},
              run=lambda: sb.write(b, "src/app.py", APP.replace("def foo(a):", "def foo(a, b):")))
        # alice only read it: bob's change is a stale read, in the digest (spec/policy.md "Signals"). The end of her
        # turn is a natural break; the digest comes at her next prompt's first tool call (spec/hooks.md).
        said = _call(m, "py-alice", a, "alice-agent", "alice", "Read", {"file_path": str(a / "README.md")})
        assert "bob-agent" not in said, said
        assert m.end_turn(str(a), "py-alice", agent="alice-agent", owner="alice").exit == 0
        said = _call(m, "py-alice", a, "alice-agent", "alice", "Read", {"file_path": str(a / "README.md")})
        assert "bob-agent" in said and "user bob" in said, said
        assert m.status().hooks - before == 11


def test_end_turn_is_a_stop_event(sb: Sandbox) -> None:
    with mascc.open(sb.main) as m:
        r = m.end_turn(str(sb.wt("a")), "py-turn", owner="alice")
        assert r.exit == 0 and r.output is None or isinstance(r.output, dict)
