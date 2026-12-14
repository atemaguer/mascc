"""The generated code (src/mascc/v1) is what scripts/gen_proto.py writes from proto/ now: it is not stale."""

from __future__ import annotations

import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parents[1]


def test_the_generated_code_is_not_stale() -> None:
    r = subprocess.run([sys.executable, str(HERE / "scripts" / "gen_proto.py"), "--check"], capture_output=True, text=True, timeout=120)
    assert r.returncode == 0, r.stderr + r.stdout
