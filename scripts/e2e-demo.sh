#!/usr/bin/env bash
# End-to-end demo: two real Claude Code agents edit the same file from two
# workspaces while mascc records every tool call. Raw payload capture is on so
# undocumented tool_response shapes can be inspected with `mascc debug capture shapes`.
#
# usage: scripts/e2e-demo.sh [model]        (default model: haiku)
# Leaves the demo repo in place and prints its path.
set -euo pipefail

MODEL="${1:-haiku}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
CLI="$ROOT/target/release/mascc"
(cd "$ROOT" && cargo build --release -q -j 4 -p mascc-cli) || { echo "cargo build failed" >&2; exit 1; }
mascc() { "$CLI" "$@"; }
command -v claude >/dev/null || { echo "claude CLI not found" >&2; exit 1; }

DEMO="$(mktemp -d "${TMPDIR:-/tmp}/mascc-e2e-XXXXXX")"
DEMO="$(cd "$DEMO" && pwd -P)"
mkdir -p "$DEMO/main/src"
cd "$DEMO/main"
git init -q -b main
cat > src/app.py <<'EOF'
def foo(a):
    return a * 2


def bar():
    return foo(1) + foo(2)


def main():
    print(bar())


if __name__ == "__main__":
    main()
EOF
cat > src/util.py <<'EOF'
from app import foo


def triple_foo(x):
    return foo(x) * 3
EOF
git add -A && git -c user.name=demo -c user.email=demo@example.com commit -q -m init
git worktree add -q -b agent-a "$DEMO/wt-a"
git worktree add -q -b agent-b "$DEMO/wt-b"

mascc setup --no-hooks >/dev/null
SETTINGS="$DEMO/hooks.json"
mascc setup --print > "$SETTINGS"

TOOLS="Read Edit Write Grep Glob Bash(python3:*) Bash(ls:*) Bash(cat:*)"
run_agent() { # name workspace prompt
  (cd "$2" && MASCC_DEBUG_CAPTURE=1 MASCC_AGENT="$1" claude -p "$3" --settings "$SETTINGS" --model "$MODEL" \
     --permission-mode acceptEdits --allowedTools "$TOOLS" > "$DEMO/$1.out" 2>&1) || echo "agent $1 exited non-zero (see $DEMO/$1.out)"
}

echo "demo repo: $DEMO"
echo "running two agents in parallel (model: $MODEL)…"
run_agent alice "$DEMO/wt-a" "Rename the function foo to double everywhere in this repo (definition and all callers, including src/util.py). Use Grep to find usages first. Then run: python3 src/app.py" &
run_agent bob "$DEMO/wt-b" "In src/app.py, change foo so it takes a second parameter factor with default 2 and returns a * factor, and add a docstring to foo. Read the file first. Do not touch other functions. Also create src/extra.py containing a function sextuple(x) that imports foo from app and returns foo(x) * 3." &
wait

cd "$DEMO/main"
echo; echo "=== mascc sessions ==="; mascc sessions || true
echo; echo "=== mascc log ==="; mascc log --limit 100 || true
echo; echo "=== mascc contention ==="; mascc contention || true

# Snapshot-isolation validation (M2a), while both agents' work is still in flight.
echo; echo "=== mascc check --all --live (both in flight) ==="; mascc check --all --live || true

# Integration through the landing check (M4): commit both agents' work, then land them as a
# merge queue. The first lands; the second is validated against the new main and rejected
# with the conflict (and its agent is warned), instead of being merged blindly.
gitc() { git -c user.name=demo -c user.email=demo@example.com "$@"; }
for wt in wt-b wt-a; do
  if [ -n "$(git -C "$DEMO/$wt" status --porcelain)" ]; then gitc -C "$DEMO/$wt" add -A && gitc -C "$DEMO/$wt" commit -q -m "$wt work"; fi
done
echo; echo "=== mascc land --all (merge queue) ==="; mascc land --all || true
echo; echo "=== main after landing ==="; git -C "$DEMO/main" log --oneline --first-parent -4
echo; echo "demo repo kept at: $DEMO   (inspect: cd $DEMO/main && $CLI debug capture shapes)"
