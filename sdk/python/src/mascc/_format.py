"""``Mascc.format``: the block of text the hooks put in the agent's context (crates/stig/live live.rs
``format_notices``, envelope.rs ``text`` and txn.rs ``Warning::extra_lines``, used by mascc-stig-sdk
``format_warnings``)."""

from __future__ import annotations

from typing import List, Optional, Tuple

from .types import Envelope, Hunk, Warning, Warnings

HEADER = "[mascc] Warnings about parallel work in this repository:"


def header(n: int) -> str:
    """The first line of a block of ``n`` warnings: how many follow (``HEADER`` when none does, only a line about held
    ones; crates/stig/live live.rs ``header``)."""
    if n == 0:
        return HEADER
    return f"[mascc] {n} warning{'' if n == 1 else 's'} about parallel work in this repository:"
# The line that ends a warning that shows a peer's code: it stays last, after the envelope and the hunks.
SEE_PREFIX = "  See their current code: "

# Notification kinds that are findings (spec/findings.md): their warnings end with the finding id.
FINDING_IDS = frozenset(
    ["ww", "stale_read", "write_skew", "phantom", "dirty_read", "read_version_mismatch", "isolation_violation", "opaque"]
)


def notice_line(
    severity: str, message: str, kind: Optional[str], head: Optional[List[str]] = None, extra: Optional[List[str]] = None
) -> str:
    """``- [<severity>] <message> [<finding id>]``, the id at the end of the first line; the ``head`` lines (the
    envelope) and the ``extra`` lines (hunks, what to do) after the message's lines, before its last line when that
    says how to see their current code."""
    lines = message.split("\n")
    lines[0] = f"- [{severity}] {lines[0]} [{kind}]" if kind in FINDING_IDS else f"- [{severity}] {lines[0]}"
    see = [lines.pop()] if len(lines) > 1 and lines[-1].startswith(SEE_PREFIX) else []
    return "\n".join(lines + list(head or []) + list(extra or []) + see)


def _where(path: str, lines: Optional[Tuple[int, int]]) -> str:
    if lines is not None and lines[0] == lines[1]:
        return f"{path} line {lines[0]}"
    if lines is not None and lines[1] > lines[0]:
        return f"{path} lines {lines[0]}–{lines[1]}"
    return path


#: What a warning's text says when both works changed the same lines (or definition) and neither landed: the envelope
#: then does not say the two changes will be combined (envelope.rs ``SAME_LINES_VERDICT``).
SAME_LINES_VERDICT = "will have to resolve a conflict"

#: How a touch matched by name only: the envelope says the change may concern the agent.
NAME_HOWS = ("uses", "read-uses", "removes")


def envelope_text(e: Envelope, message: str) -> List[str]:
    """The envelope's lines under a warning (crates/stig/live envelope.rs ``text``)."""
    work: List[str] = []
    if e.who.user:
        work.append(f"user {e.who.user}")
    if e.why.task:
        work.append(f'task "{e.why.task}"')
    if e.why.commit_message:
        work.append(f'last commit "{e.why.commit_message}"')
    state = e.state or ""
    if e.state == "committed" and e.who.branch and e.not_on:
        state = f"committed on {e.who.branch}, not on {e.not_on}"
    if e.state in ("uncommitted", "committed"):
        if e.active is True:
            state += ", still being worked on"
        elif e.active is False:
            state += ", not worked on now"
    if state:
        work.append(state)
    out: List[str] = []
    if work:
        out.append(f"  Their work: {'; '.join(work)}.")
    you: List[str] = []
    # A match by name says only that the change may concern the agent (the warning's text says why); the stronger
    # words are for what mascc knows: overlapping lines, and parsed code.
    by_name = bool(e.why_you) and all(t.how in NAME_HOWS for t in e.why_you)
    if by_name:
        if e.why_you[0].how == "removes":
            you.append("When both land, their new reference breaks unless one of you adapts (matched by name).")
        else:
            you.append("It may concern you: a name matches, mascc did not check more.")
    elif e.order is not None:

        def touch(hows: Tuple[str, ...]) -> str:
            for t in e.why_you:
                if t.how in hows:
                    return _where(t.path, t.lines)
            return "this file"

        wrote, read = touch(("wrote", "calls")), touch(("read",))
        said = _order_text(e.state, e.order.relation, e.merged, wrote, read, SAME_LINES_VERDICT in message)
        if said:
            you.append(said)
    if e.state in ("uncommitted", "committed"):
        # Not landed: in another workspace, not in the agent's files; said only when nothing above says it.
        if not you:
            you.append("Nothing is decided until one of you lands.")
    elif e.merged is True:
        you.append("Merged into your workspace.")
    elif e.merged is False and e.state == "landed":
        you.append("Not merged into your workspace yet.")
    if e.state not in ("uncommitted", "committed"):
        if e.blocks_landing is True:
            you.append("Your landing would be rejected for it now.")
        elif e.blocks_landing is False and e.state == "landed":
            you.append("It doesn't block your landing.")
    if you:
        out.append(f"  For you: {' '.join(you)}")
    if e.todo and not any(c in message for c in ("mascc diff", "mascc check", "git merge")):
        out.append(f"  Do: {e.todo}")
    return out


def _order_text(
    state: Optional[str], relation: str, merged: Optional[bool], wrote: str, read: str, same_lines: bool = False
) -> Optional[str]:
    """The order of the change and the agent's read or write, claiming only what is true (envelope.rs `order_text`):
    stale only when the change landed; a change not landed meets the agent's when both land (``same_lines``: the
    warning says both changed the same lines, so they conflict rather than combine)."""
    write = relation in ("after-write", "before-write")
    if state in ("uncommitted", "committed"):
        if write and same_lines:
            return f"Your change to {wrote} and theirs overlap: they conflict when the second of you lands."
        if write:
            return f"Your change to {wrote} and theirs will be combined when both land; check they fit together."
        if relation in ("after-read", "before-read"):
            return f"What you read in {read} does not have their change: they have not landed it."
        return None
    if state == "landed":
        if merged is True and relation == "before-write":
            return f"Your write of {wrote} came after it."
        if merged is True and relation == "before-read":
            return f"Your read of {read} came after it."
        return {
            "after-write": f"It came after your write of {wrote}: what you built is stale.",
            "before-write": f"Your write of {wrote} came after it, without it: what you built is stale.",
            "after-read": f"It came after your read of {read}: what you looked at changed.",
            "before-read": f"Your read of {read} came after it, without it: what you looked at is out of date.",
        }.get(relation)
    if state is None:
        return {
            "after-write": f"It came after your write of {wrote}.",
            "before-write": f"Your write of {wrote} came after it.",
            "after-read": f"It came after your read of {read}.",
            "before-read": f"Your read of {read} came after it.",
        }.get(relation)
    return None


def hunk_lines(hunks: List[Hunk], more: int, no_commands: bool = False) -> List[str]:
    out: List[str] = []
    for h in hunks:
        out.append(f"  Their change, {h.path} {h.header}:")
        out.extend(f"    {x}" for x in h.lines)
    if more > 0 and hunks:
        tail = "." if no_commands else f": `mascc diff --uncommitted {hunks[0].path}`"
        out.append(f"  {more} more {'hunk' if more == 1 else 'hunks'} in this change{tail}")
    return out


def extra_lines(w: Warning, no_commands: bool = False) -> Tuple[List[str], List[str]]:
    """What a warning adds to its text: its envelope (under the first line), then its hunks and what to do."""
    hunks = hunk_lines(w.hunks, w.more_hunks, no_commands)
    env = envelope_text(w.envelope, w.text + "\n" + "\n".join(hunks)) if w.envelope is not None else []
    todo = [x for x in env if x.startswith("  Do:")]
    return [x for x in env if not x.startswith("  Do:")], hunks + todo


def format_warnings(warnings: Warnings) -> str:
    """The text block for the agent; ``""`` for no warnings. Starts with ``[mascc]``; uses ``warnings.more``."""
    if not warnings.warnings and not warnings.held:
        return ""
    # automation.lander harness: the harness runs mascc, so no line tells the agent to run a mascc command.
    nc = warnings.no_commands
    lines = [notice_line(w.severity, w.text, w.kind, *extra_lines(w, nc)) for w in warnings.warnings]
    if warnings.more > 0:
        lines.append(f"- …and {warnings.more} more." if nc else f"- …and {warnings.more} more (run `mascc check --live` in this workspace to see all).")
    if warnings.held:
        lines.append(warnings.held)
    return header(len(warnings.warnings)) + "\n" + "\n".join(lines)
