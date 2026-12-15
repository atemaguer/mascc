#!/bin/sh
# Exercise only disposable repositories and a local board. Run with an absolute binary path.
set -eu
case "$1" in /*) bin=$1 ;; *) echo 'pass an absolute path to mascc' >&2; exit 2 ;; esac
root=$(mktemp -d /tmp/mascc-first.XXXXXXXX)
pid=
cluster=
stop_board() {
    if [ -n "$pid" ]; then
        kill "$pid" 2>/dev/null || :
        wait "$pid" || :
        pid=
    fi
}
cleanup() {
    stop_board
    if [ -n "$cluster" ]; then pg_ctl -D "$cluster" -m fast stop; fi
    rm -rf "$root"
}
trap cleanup EXIT
trap 'exit 1' INT TERM
export HOME="$root" MASCC_HOME="$root/data" MASCC_BOARD_PROJECT=demo GIT_CONFIG_NOSYSTEM=1
unset MASCC_BOARD_DATABASE MASCC_BOARD_SERVER MASCC_BOARD_TOKEN MASCC_REPO MASCC_STORE
# Optional, fully isolated Postgres restore. Never use a developer's database.
if [ "${2:-}" = --postgres ]; then
    PATH="$(pg_config --bindir):$PATH"
    export PATH PGHOST="$root" PGUSER=mascc
    unset PGDATABASE PGSERVICE PGSERVICEFILE PGOPTIONS
    PGPORT=$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1])')
    export PGPORT
    umask 077
    openssl rand -hex 24 > "$root/password"
    initdb -D "$root/pg" -U mascc --auth-local=trust --auth-host=scram-sha-256 --pwfile="$root/password" >/dev/null
    pg_ctl -D "$root/pg" -o "-p $PGPORT -k $root -h 127.0.0.1" -l "$root/postgres.log" start
    cluster="$root/pg"
    createdb source_board
    DATABASE="postgres://mascc:$(cat "$root/password")@127.0.0.1:$PGPORT"
    export MASCC_BOARD_DATABASE="$DATABASE/source_board?sslmode=disable"
fi
export GIT_AUTHOR_NAME=Example GIT_AUTHOR_EMAIL=example@example.org
export GIT_COMMITTER_NAME="$GIT_AUTHOR_NAME" GIT_COMMITTER_EMAIL="$GIT_AUTHOR_EMAIL"
cd "$root"
git init -qb main repo
cd repo
git commit --allow-empty -qm initial
"$bin" setup --agent claude-code --landing manual
"$bin" hook --help </dev/null | grep -q -- --agent
echo '{"version":1,"landing":{"checks":["exit 17"]}}' > .mascc/policy.json
"$bin" policy show --target main | grep -q 'Warning:'
"$bin" status | grep -q 'Warning:'
git add -f .mascc/policy.json
git commit -qm policy
"$bin" worktree new example
cd ../repo.worktrees/example
echo example > file
git add file
git commit -qm example
"$bin" policy show --target main --json > "$root/policy"
before=$(git rev-parse main)
if "$bin" land --dry-run --json > "$root/result"; then exit 1; fi
test "$before" = "$(git rev-parse main)"
python3 - "$root" <<'PY'
import json, pathlib, sys
root = pathlib.Path(sys.argv[1])
policy = json.loads((root / "policy").read_text())
result = json.loads((root / "result").read_text())["results"][0]
assert result["result"] == "rejected", result
assert [c["command"] for c in result["checks"]] == policy["landing"]["checks"] == ["exit 17"]
PY
cd "$root"
start_board() {
    "$bin" board serve >board.log 2>&1 &
    pid=$!
    n=0
    until "$bin" board open >/dev/null 2>&1; do
        n=$((n+1))
        if [ "$n" -ge 100 ] || ! kill -0 "$pid" 2>/dev/null; then cat board.log >&2; exit 1; fi
        sleep 0.1
    done
}
start_board
"$bin" board post dev 'who takes the billing refactor?'
"$bin" task create dev 'move charge() to the new currency type'
"$bin" task run --ready dev -- sh -c 'echo "task ran"'
"$bin" task list dev | grep -q 'done'
"$bin" task create dev 'recover this claim'
"$bin" task claim --ready dev
stop_board
if [ -n "$cluster" ]; then
    pg_dump -Fc -f board.dump source_board
    createdb restored_board
    pg_restore --exit-on-error -d restored_board board.dump
    export MASCC_BOARD_DATABASE="$DATABASE/restored_board?sslmode=disable"
fi
# Restore into a fresh state directory. Keep the repository and worktree paths unchanged.
cp -R "$MASCC_HOME" "$root/backup"
mv "$MASCC_HOME" "$root/original"
cp -R "$root/backup" "$MASCC_HOME"
start_board
"$bin" task list dev > tasks
grep 'done.*move charge' tasks
grep 'claimed.*recover this claim' tasks
cd repo.worktrees/example
test "$before" = "$(git rev-parse main)"
"$bin" status --json > "$root/restored"
python3 - "$root/restored" <<'PY'
import json, sys
status = json.load(open(sys.argv[1]))
assert status["enabled"] and status["waiting"], status
PY
echo "first run and offline restore passed"
