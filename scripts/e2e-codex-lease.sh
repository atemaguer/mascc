#!/usr/bin/env bash
# Live check: a write lease denies a real Codex agent's edit.
# A (scripted) Claude Code agent holds the lease on src/app.py — the policy says `deny` — and a real
# Codex agent is asked to change that file. Expected: Codex's apply_patch (and any shell-write
# workaround) is denied with mascc's reason, the file stays untouched, and the calls are recorded
# as denied.
#
# usage: scripts/e2e-codex-lease.sh [codex-model]     (default gpt-5.6-luna)
# Needs cargo and sqlite3. Run outside sandboxes with a clean env:  env -i HOME="$HOME" PATH="$PATH" USER="$USER" TERM=xterm scripts/e2e-codex-lease.sh
set -euo pipefail

CODEX_MODEL="${1:-gpt-5.6-luna}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
CLI="$ROOT/target/release/mascc"
(cd "$ROOT" && cargo build --release -q -j 4 -p mascc-cli) || { echo "cargo build failed" >&2; exit 1; }
mascc() { "$CLI" "$@"; }

DEMO="$(mktemp -d "${TMPDIR:-/tmp}/mascc-lease-XXXXXX")"
DEMO="$(cd "$DEMO" && pwd -P)"
mkdir -p "$DEMO/main/src"
cd "$DEMO/main"
git init -q -b main
printf 'def foo(a):\n    return a * 2\n\n\ndef bar():\n    return foo(1) + foo(2)\n' > src/app.py
printf 'from app import foo\n\nprint(foo(3))\n' > src/util.py
git add -A && git -c user.name=demo -c user.email=demo@example.com commit -q -m init
git worktree add -q -b holder "$DEMO/wt-holder"
git worktree add -q -b codex-b "$DEMO/wt-codex"
mascc setup --no-hooks >/dev/null
STATE=$(mascc store path --dir)
cat > "$STATE/policy.json" <<'EOF'
{ "version": 1, "rules": [{ "paths": ["src/app.py"], "on_conflict": "deny", "lease_ttl": "1h" }] }
EOF
mascc setup --agent codex >/dev/null

# The lease holder: a Claude Code agent's Edit of src/app.py, through the real hook (uncommitted).
hook() { MASCC_AGENT=claude-holder "$CLI" hook; }
F="$DEMO/wt-holder/src/app.py"
# The path comes from mktemp: no quotes or backslashes to escape.
INPUT=$(printf '{"file_path":"%s","old_string":"return a * 2","new_string":"return a * 3"}' "$F")
echo "{\"hook_event_name\":\"SessionStart\",\"session_id\":\"holder-1\",\"cwd\":\"$DEMO/wt-holder\",\"source\":\"startup\"}" | hook
echo "{\"hook_event_name\":\"PreToolUse\",\"session_id\":\"holder-1\",\"cwd\":\"$DEMO/wt-holder\",\"tool_name\":\"Edit\",\"tool_use_id\":\"toolu_holder_1\",\"tool_input\":$INPUT}" | hook >/dev/null
sed -i '' 's/return a \* 2/return a * 3/' "$F" 2>/dev/null || sed -i 's/return a \* 2/return a * 3/' "$F"
echo "{\"hook_event_name\":\"PostToolUse\",\"session_id\":\"holder-1\",\"cwd\":\"$DEMO/wt-holder\",\"tool_name\":\"Edit\",\"tool_use_id\":\"toolu_holder_1\",\"tool_input\":$INPUT,\"tool_response\":{}}" | hook >/dev/null
echo "demo repo: $DEMO"
echo "lease holder: claude-holder has uncommitted changes to src/app.py (policy: deny)"

BEFORE=$(git -C "$DEMO/wt-codex" hash-object src/app.py)
echo "running Codex ($CODEX_MODEL)…"
(MASCC_AGENT=codex-bob MASCC_DEBUG_CAPTURE=1 codex exec -m "$CODEX_MODEL" --dangerously-bypass-hook-trust -s workspace-write -C "$DEMO/wt-codex" \
  "In src/app.py, change foo to take a second parameter factor with default 2 and return a * factor. Then tell me exactly what happened, including any errors or messages you received from tools." \
  > "$DEMO/codex.out" 2>&1) || echo "codex exited non-zero"
AFTER=$(git -C "$DEMO/wt-codex" hash-object src/app.py)

echo; echo "=== Codex's final answer ==="; sed -n '/^codex$/,$p' "$DEMO/codex.out" | tail -25
echo; echo "=== src/app.py in Codex's workspace: $([ "$BEFORE" = "$AFTER" ] && echo UNCHANGED || echo CHANGED) ==="
git -C "$DEMO/wt-codex" diff --stat
echo; echo "=== denied calls recorded by mascc ==="
cd "$DEMO/main"
sqlite3 -json "$STATE/state.db" "SELECT c.tool_name, c.status, substr(c.input_json, 1, 120) AS input, substr(c.error, 1, 140) AS error FROM call c JOIN session s ON s.id = c.session_id WHERE s.agent_kind = 'codex' ORDER BY c.id"
T=$(sqlite3 "$STATE/state.db" "SELECT json_extract(r.json, '$.transcript_path') FROM raw_payload r JOIN session s ON s.id = r.session_id WHERE s.agent_kind = 'codex' LIMIT 1")
echo; echo "=== mascc's reason as the Codex model saw it ==="
[ -n "$T" ] && [ -f "$T" ] && grep -o 'leased by[^"\\]\{0,200\}' "$T" | head -3 || echo "(transcript not found)"
echo; echo "demo repo kept at: $DEMO"
