#!/bin/sh
# scripts/sandbox-container-check.sh: a real sandbox with no network, reached only through `mascc gateway`.
#
# Run it from a checkout on a machine with Docker (OrbStack or Docker Desktop on macOS, or Docker on Linux). Not
# part of `cargo test`. Every container runs with --network none. What it does, in a private scratch directory:
#
#   1. builds mascc for Linux in a container (rust:1-bookworm, this Docker's own architecture): the crates come
#      read-only from this machine's cargo registry (~/.cargo/registry), `cargo build --offline --locked`;
#   2. the outside machine, a container: a repository with mascc set up, its shared remote, `mascc serve --listen
#      127.0.0.1:0` with TLS and a gateway token, and `mascc gateway` with one sandbox, whose socket is on a Docker
#      volume (a socket of the macOS host can't be mounted into a container: OrbStack and Docker Desktop do not
#      forward them, so the gateway runs on Linux too);
#   3. the sandbox, another container: only that volume mounted (-v <volume>:/run/mascc). It checks it has no network
#      interface but loopback, then joins a clone through the socket (git clone mascc::/run/mascc/sb.sock), commits,
#      publishes, lands with `mascc land`, fetches and pushes;
#   4. on the outside machine: the landing is on the shared remote, the pushed branch too, the coordinator recorded
#      the gateway's identity (not the machine the sandbox claimed), and the gateway's log has the requests.
#
# Environment: IMAGE (default rust:1-bookworm), KEEP=1 keeps the scratch directory. Exit 0 when every check passed.
set -eu

root=$(pwd)
image=${IMAGE:-rust:1-bookworm}
[ -f "$root/Cargo.toml" ] && [ -d "$root/crates/stig/server" ] || { echo "run it from a mascc checkout" >&2; exit 2; }
command -v docker >/dev/null || { echo "docker is not installed" >&2; exit 2; }
platform="linux/$(docker version --format '{{.Server.Arch}}')"

S=$(mktemp -d)
tag=$(basename "$S" | tr -cd 'a-zA-Z0-9' | tr 'A-Z' 'a-z')
volume="mascc-gw-check-$tag"
outside="mascc-gw-outside-$tag"
cleanup() {
  docker rm -f "$outside" > /dev/null 2>&1 || true
  docker volume rm "$volume" > /dev/null 2>&1 || true
  if [ "${KEEP:-}" = 1 ]; then echo "kept: $S"; else rm -rf "$S"; fi
}
trap cleanup EXIT INT TERM
fail() {
  echo "FAIL: $*" >&2
  if [ -f "$S/outside.log" ]; then sed 's/^/  outside: /' "$S/outside.log" >&2; fi
  exit 1
}
ok() { echo "ok: $*"; }

echo "== 1. mascc for Linux ($platform), built in $image with no network"
mkdir -p "$S/target" "$S/linux"
docker run --rm --platform "$platform" --network none \
  -v "$root":/src:ro \
  -v "$HOME/.cargo/registry/index":/cargo/registry/index:ro \
  -v "$HOME/.cargo/registry/cache":/cargo/registry/cache:ro \
  -v "$S/target":/target -e CARGO_HOME=/cargo -e CARGO_TARGET_DIR=/target \
  "$image" sh -c 'cd /src && cargo build --release --offline --locked -q -p mascc-cli && uname -m' > "$S/arch"
cp "$S/target/release/mascc" "$S/linux/mascc"
rm -rf "$S/target"
ok "built a $(cat "$S/arch") Linux binary ($(wc -c < "$S/linux/mascc" | tr -d ' ') bytes)"

cat > "$S/common.sh" <<'END_COMMON'
set -eu
export GIT_CONFIG_NOSYSTEM=1 MASCC_DAEMON=off
export GIT_AUTHOR_NAME=check GIT_AUTHOR_EMAIL=check@example.com GIT_COMMITTER_NAME=check GIT_COMMITTER_EMAIL=check@example.com
ln -sf /opt/mascc/mascc /usr/local/bin/mascc
ln -sf /opt/mascc/mascc /usr/local/bin/git-remote-mascc
END_COMMON

cat > "$S/outside.sh" <<'END_OUTSIDE'
. /check/common.sh
export HOME=/outside MASCC_MACHINE=coord
mkdir -p /outside/coord/pkg /outside/gw
cd /outside/coord
git init -q -b main
printf 'def area(w, h):\n    return w * h\n' > pkg/geo.py
printf 'from pkg import geo\n\n\ndef summary(w, h):\n    return "area " + str(geo.area(w, h))\n' > pkg/report.py
git add -A && git commit -q -m start
mascc setup --agent claude-code --no-git-hooks > /dev/null
git add -A && git commit -q -m "mascc policy" || true
ca=$(mascc serve --tls-init 2>/dev/null)
gw_token=$(mascc serve --token-add gw --gateway 2>/dev/null)
remote=$(mascc workspace remote)
echo "$remote" > /outside/remote
mascc serve --tick 20 --listen 127.0.0.1:0 2> /outside/serve.err &
i=0; until grep -q 'https://127.0.0.1:' /outside/serve.err; do i=$((i+1)); [ $i -lt 300 ] || { cat /outside/serve.err; exit 1; }; sleep 0.1; done
port=$(sed -n 's/.*https:\/\/127\.0\.0\.1:\([0-9]*\).*/\1/p' /outside/serve.err | head -1)
printf '%s\n' "$gw_token" > /outside/gw/gw.token; chmod 600 /outside/gw/gw.token
cat > /outside/gw/gateway.json <<JSON
{
  "coordinator": "127.0.0.1:$port",
  "ca": "$ca",
  "token_file": "gw.token",
  "log": "gateway.log",
  "sandboxes": [
    { "id": "box-1", "user": "carol", "agent": "agent-1", "socket": "/run/mascc/sb.sock", "remote": "$remote", "socket_mode": "0666" }
  ]
}
JSON
cd /outside/gw
mascc gateway --config gateway.json 2> /outside/gw.err &
i=0; until grep -q 'relaying for' /outside/gw.err; do i=$((i+1)); [ $i -lt 300 ] || { cat /outside/gw.err; exit 1; }; sleep 0.1; done
cat /outside/serve.err /outside/gw.err
touch /check/ready
sleep 3600
END_OUTSIDE

cat > "$S/inside.sh" <<'END_INSIDE'
. /check/common.sh
export HOME=/root MASCC_MACHINE=claimed
unset MASCC_SERVER MASCC_TOKEN MASCC_CA || true
if [ "$(ls /sys/class/net)" != "lo" ]; then echo "the sandbox has a network: $(ls /sys/class/net)"; exit 1; fi
echo "inside: network interfaces: $(ls /sys/class/net); in /run/mascc: $(ls /run/mascc)"
mascc workspace new --kind sandbox a --gateway /run/mascc/sb.sock --dir /work/a --json
cd /work/a
# An agent's Write, through its hooks (PreToolUse, the write, PostToolUse): the hook answers at once and queues.
content='def area(w, h):\n    return w * h\n\n\ndef perimeter(w, h):\n    return 2 * (w + h)\n'
event() {
  printf '{"session_id":"box-session","transcript_path":"/root/t.jsonl","cwd":"/work/a","hook_event_name":"%s","tool_name":"Write","tool_input":{"file_path":"/work/a/pkg/geo.py","content":"%s"},"tool_use_id":"toolu_box_1"%s}' "$1" "$content" "$2" \
    | MASCC_HOOK=1 mascc hook --agent claude-code > /dev/null
}
event PreToolUse ""
printf "$content" > pkg/geo.py
event PostToolUse ',"tool_response":{"type":"update","filePath":"/work/a/pkg/geo.py"}'
git commit -q -am "box: perimeter"
mascc workspace publish
mascc land --json > /work/land.json || { cat /work/land.json; exit 1; }
grep -q '"result": "landed"' /work/land.json || { cat /work/land.json; exit 1; }
git fetch -q origin
git push -q origin HEAD:refs/heads/from-the-box
echo "inside: landed, fetched and pushed"
END_INSIDE

cat > "$S/verify.sh" <<'END_VERIFY'
. /check/common.sh
export HOME=/outside MASCC_MACHINE=coord
remote=$(cat /outside/remote)
cd /outside/coord
git --git-dir "$remote" show refs/heads/main:pkg/geo.py | grep -q perimeter || { echo "the landing is not on the shared remote"; exit 1; }
git --git-dir "$remote" rev-parse -q --verify refs/heads/from-the-box > /dev/null || { echo "the pushed branch is not on the shared remote"; exit 1; }
echo "outside: the shared remote has the landing and the pushed branch"
python3 - "$(mascc store path)" /outside/gw/gateway.log <<'END_PY'
import json, sqlite3, sys
db = sqlite3.connect(sys.argv[1])
row = db.execute("select machine, user from workspace where kind = 'sandbox'").fetchall()
assert row == [("box-1", "carol")], row
label = db.execute("select label from session where id = 'box-session'").fetchall()
assert label == [("agent-1",)], label
print("outside: the coordinator recorded the workspace on box-1 for carol and the session as agent-1 (the sandbox claimed machine 'claimed')")
recs = [json.loads(l) for l in open(sys.argv[2])]
assert all(r["sandbox"] == "box-1" and r["user"] == "carol" and r["agent"] == "agent-1" for r in recs), recs
methods = {r.get("method") for r in recs if r["kind"] == "grpc"}
for m in ["RegisterWorkspace", "Forward", "Commit"]:
    assert "/mascc.v1.Mascc/" + m in methods, (m, methods)
bad = [r for r in recs if r["result"] not in ("ok", "cancelled")]
assert not bad, bad
pushed = [x["ref"] for r in recs if r.get("service") == "git-receive-pack" for x in r.get("refs", []) if x["result"] == "ok"]
assert "refs/heads/from-the-box" in pushed, pushed
fetches = [r for r in recs if r.get("service") == "git-upload-pack"]
assert fetches, recs
print("outside: the gateway's log has %d requests: %d gRPC calls, %d fetches, %d pushes (refs: %s)" % (
    len(recs), len([r for r in recs if r["kind"] == "grpc"]), len(fetches),
    len([r for r in recs if r.get("service") == "git-receive-pack"]), ", ".join(sorted(set(pushed)))))
END_PY
END_VERIFY

echo "== 2. the outside machine: the coordinator and the gateway, in a container with no network"
docker volume create "$volume" > /dev/null
docker run -d --rm --name "$outside" --platform "$platform" --network none \
  -v "$volume":/run/mascc -v "$S/linux":/opt/mascc:ro -v "$S":/check \
  "$image" sh -c 'sh /check/outside.sh > /check/outside.log 2>&1' > /dev/null
i=0
until [ -f "$S/ready" ]; do
  i=$((i+1)); [ $i -lt 600 ] || fail "the outside machine did not start"
  docker inspect "$outside" > /dev/null 2>&1 || fail "the outside machine stopped"
  sleep 0.1
done
sed 's/^/  /' "$S/outside.log"
ok "coordinator and gateway up; the gateway's socket is on the volume $volume"

echo "== 3. the sandbox: a container with no network and only the socket's volume"
docker run --rm --platform "$platform" --network none \
  -v "$volume":/run/mascc -v "$S/linux":/opt/mascc:ro -v "$S/common.sh":/check/common.sh:ro -v "$S/inside.sh":/check/inside.sh:ro \
  "$image" sh /check/inside.sh || fail "inside the sandbox (see above)"
ok "the sandbox joined, landed, fetched and pushed through the socket"

echo "== 4. what arrived outside"
docker exec "$outside" sh /check/verify.sh || fail "the checks outside"
echo "PASS"
