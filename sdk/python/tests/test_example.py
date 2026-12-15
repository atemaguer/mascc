"""examples/two_agents.py says what examples/two_agents.rs says."""

from __future__ import annotations

import os
import subprocess
import sys
from pathlib import Path

import pytest

from conftest import CHECKOUT

HERE = Path(__file__).resolve().parents[1]
RUST_EXAMPLE = Path(os.environ.get("MASCC_EXAMPLE_BIN", CHECKOUT / "target" / "release" / "examples" / "two_agents"))


def run(argv: list[str], env: dict[str, str], cwd: Path) -> str:
    r = subprocess.run(argv, cwd=cwd, env=env, capture_output=True, text=True, timeout=300)
    assert r.returncode == 0, r.stderr
    return r.stdout


def test_the_python_example_prints_what_the_rust_example_prints(env: Path, bin: str) -> None:
    e = dict(os.environ, MASCC_BIN=bin)
    e.pop("MASCC_HOME", None)  # each example keeps its state in its own temporary directory
    py = run([sys.executable, str(HERE / "examples" / "two_agents.py")], e, env)
    assert py.startswith("warning for reporter: high stale_read src/geometry.py area (signature) from refactorer\n")
    assert "\nrefactorer: landed\nreporter: rejected: 1 blocking finding" in py
    if not RUST_EXAMPLE.exists():
        pytest.skip(f"no {RUST_EXAMPLE}: build it with `cargo build --release -p mascc-stig-sdk --example two_agents`")
    rust = run([str(RUST_EXAMPLE)], e, env)
    assert py == rust
