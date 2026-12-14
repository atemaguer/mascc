"""Generate the Python code of mascc.v1 and mascc.board.v1 from the repository's proto/ (spec/grpc.md, "Generating
clients"; spec/board.md §10.1).

    uv run python scripts/gen_proto.py            # (in sdk/python) write src/mascc/v1 and src/mascc/board/v1
    uv run python scripts/gen_proto.py --check    # exit 1 if either differs from what it would write

The output is two packages, one per proto package: ``mascc.v1`` (stig) and ``mascc.board.v1`` (the
board), each with ``<name>_pb2.py`` and ``<name>_pb2.pyi`` (the messages) for each file of its proto directory, and
the stub of its service (``mascc_pb2_grpc.py``, ``board_pb2_grpc.py``). The generated files import each other as
``mascc.v1.<name>_pb2`` and ``mascc.board.v1.<name>_pb2``: these packages. Neither imports the other. The protoc is
grpcio-tools' (a dev dependency, pinned in pyproject.toml so that the output does not change from one machine to
another). Never edit the output by hand.
"""

from __future__ import annotations

import filecmp
import os
import shutil
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parents[1]
PROTO = HERE.parents[1] / "proto"
SRC = HERE / "src"

# (the proto directory and the Python package, the file that has the service, the package's __init__.py)
PACKAGES = [
    ("mascc/v1", "mascc_pb2_grpc.py",
     '"""mascc.v1, generated from proto/mascc/v1 by scripts/gen_proto.py: do not edit."""\n'),
    ("mascc/board/v1", "board_pb2_grpc.py",
     '"""mascc.board.v1, generated from proto/mascc/board/v1 by scripts/gen_proto.py: do not edit."""\n'),
]


def generate(out_root: Path) -> list[Path]:
    """Write the packages into ``out_root`` (``out_root/mascc/v1``, ...); return their directories."""
    import grpc_tools
    from grpc_tools import protoc

    well_known = os.path.join(os.path.dirname(grpc_tools.__file__), "_proto")
    out = []
    for rel, service, init in PACKAGES:
        files = sorted(str(p.relative_to(PROTO)) for p in (PROTO / rel).glob("*.proto"))
        args = ["protoc", f"-I{PROTO}", f"-I{well_known}", f"--python_out={out_root}", f"--pyi_out={out_root}",
                f"--grpc_python_out={out_root}", *files]
        if protoc.main(args) != 0:
            raise SystemExit("protoc failed")
        pkg = out_root / rel
        # Only the service file has a service: the other *_pb2_grpc.py files are empty modules.
        for p in pkg.glob("*_pb2_grpc.py"):
            if p.name != service:
                p.unlink()
        (pkg / "__init__.py").write_text(init)
        out.append(pkg)
    return out


def same(a: Path, b: Path) -> bool:
    names = sorted(p.name for p in a.iterdir() if p.is_file())
    if names != sorted(p.name for p in b.iterdir() if p.is_file() and p.suffix != ".pyc"):
        return False
    return all(filecmp.cmp(a / n, b / n, shallow=False) for n in names)


def main() -> int:
    check = "--check" in sys.argv[1:]
    tmp = Path(tempfile.mkdtemp(prefix="mascc-gen-"))
    try:
        pkgs = generate(tmp)
        stale = 0
        for pkg in pkgs:
            dest = SRC / pkg.relative_to(tmp)
            if check:
                if not (dest.is_dir() and same(pkg, dest)):
                    print(f"{dest} is stale: run `uv run python scripts/gen_proto.py` in sdk/python", file=sys.stderr)
                    stale = 1
                continue
            if dest.exists():
                shutil.rmtree(dest)
            shutil.copytree(pkg, dest)
        return stale
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


if __name__ == "__main__":
    sys.exit(main())
