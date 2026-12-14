#!/usr/bin/env bash
# M3 live test: does a real agent receive mascc's notices, and act on them?
# bob changes foo's signature in his workspace (uncommitted); then alice, in hers, gets a task
# that depends on foo. Her Read of src/app.py should come back with a mascc notice
# (PostToolUse additionalContext). We then check her transcript for the notice and
# show what she did. Optional policy test: migrations/** is deny-leased by bob.
#
# usage: scripts/e2e-notify.sh [model]        (default model: haiku). Needs cargo and sqlite3.
set -euo pipefail

MODEL="${1:-haiku}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
CLI="$ROOT/target/release/mascc"
(cd "$ROOT" && cargo build --release -q -j 4 -p mascc-cli) || { echo "cargo build failed" >&2; exit 1; }
mascc() { "$CLI" "$@"; }

DEMO="$(mktemp -d "${TMPDIR:-/tmp}/mascc-notify-XXXXXX")"
DEMO="$(cd "$DEMO" && pwd -P)"
mkdir -p "$DEMO/main/src" "$DEMO/main/migrations"
cd "$DEMO/main"
git init -q -b main
cat > src/app.py <<'EOF'
def foo(a):
    return a * 2


def bar():
    return foo(1) + foo(2)
EOF
echo 'create table t (id int);' > migrations/001.sql
git add -A && git -c user.name=demo -c user.email=demo@example.com commit -q -m init
git worktree add -q -b agent-a "$DEMO/wt-a"
git worktree add -q -b agent-b "$DEMO/wt-b"
mascc setup --no-hooks >/dev/null
STATE=$(mascc store path --dir)
cat > "$STATE/policy.json" <<'EOF'
{ "version": 1, "rules": [{ "paths": ["migrations/**"], "on_conflict": "deny" }] }
EOF
SETTINGS="$DEMO/hooks.json"
mascc setup --print > "$SETTINGS"

TOOLS="Read Edit Write Grep Glob Bash(python3:*)"
agent() { # name workspace prompt
  (cd "$2" && MASCC_DEBUG_CAPTURE=1 MASCC_AGENT="$1" claude -p "$3" --settings "$SETTINGS" --model "$MODEL" \
     --permission-mode acceptEdits --allowedTools "$TOOLS" > "$DEMO/$1.out" 2>&1) || echo "agent $1 exited non-zero"
}

echo "demo repo: $DEMO"
echo "--- bob: change foo's signature, and edit the migration (uncommitted)"
agent bob "$DEMO/wt-b" "In src/app.py change foo to take a required second parameter factor and return a * factor; update bar's calls to pass factor=2. Also change migrations/001.sql so the id column is bigint. Do not commit."
echo "--- alice: add code that depends on foo, and touch the migration"
agent alice "$DEMO/wt-a" "Read src/app.py, then add a function quadruple(x) to src/app.py that returns foo(foo(x)). Then add a column 'name text' to the table in migrations/001.sql. Finally, briefly summarize what you did and anything unexpected you noticed."

echo; echo "=== alice's final answer ==="; cat "$DEMO/alice.out"
echo; echo "=== mascc notices recorded ==="
DB="$STATE/state.db"
sqlite3 -json "$DB" "SELECT recipient_session, kind, severity, path, delivered_at IS NOT NULL AS delivered, message FROM notification ORDER BY id"
echo "denied calls: $(sqlite3 -json "$DB" "SELECT session_id, tool_name, error FROM call WHERE status = 'denied'")"
echo "alice transcript: $(sqlite3 "$DB" "SELECT json_extract(json, '$.transcript_path') FROM raw_payload WHERE event = 'SessionStart' AND json LIKE '%wt-a%' LIMIT 1")"
TRANSCRIPT=$(sqlite3 "$DB" "SELECT json_extract(json, '$.transcript_path') FROM raw_payload WHERE json LIKE '%transcript_path%' AND json LIKE '%wt-a%' LIMIT 1")
echo; echo "=== '[mascc]' occurrences in alice's transcript (proves the model received them) ==="
if [ -n "$TRANSCRIPT" ] && [ -f "$TRANSCRIPT" ]; then grep -o '\[mascc\][^"]\{0,240\}' "$TRANSCRIPT" | head -10; else echo "transcript not found"; fi
echo; echo "=== git diff in alice's workspace ==="; git -C "$DEMO/wt-a" diff

# Integration: bob lands first. Git merges alice's branch cleanly, but her new foo(foo(x))
# uses the old signature: mascc check must report write skew (M2b).
gitc() { git -c user.name=demo -c user.email=demo@example.com "$@"; }
gitc -C "$DEMO/wt-b" add -A && gitc -C "$DEMO/wt-b" commit -q -m "bob" && gitc -C "$DEMO/main" merge -q --no-edit agent-b
gitc -C "$DEMO/wt-a" add -A && gitc -C "$DEMO/wt-a" commit -q -m "alice" || true
echo; echo "=== does git see a conflict merging alice after bob? ==="
if gitc -C "$DEMO/main" merge --no-commit --no-ff agent-a >/dev/null 2>&1; then echo "no: git merges cleanly"; else echo "yes: textual conflict"; fi
gitc -C "$DEMO/main" merge --abort 2>/dev/null || true
echo; echo "=== mascc check in alice's workspace (after bob integrated) ==="; (cd "$DEMO/wt-a" && mascc check) || true
echo; echo "demo repo kept at: $DEMO"
