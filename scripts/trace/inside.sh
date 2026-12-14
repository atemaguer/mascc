#!/usr/bin/env bash
# Run by scripts/trace/container-test.sh inside the container: /src is the checkout (read-only), /target the build,
# /out what is handed back. MODE: test, overhead or record.
set -euo pipefail
export CARGO_HOME=/cargo CARGO_TARGET_DIR=/target CARGO_NET_OFFLINE=true
mkdir -p /cargo/registry
[ -d /cargo/registry/cache ] || cp -a /registry/cache /registry/index /cargo/registry/
chmod -R a+rwX /out
# An unprivileged user, with no capabilities, runs everything that traces.
user() { setpriv --reuid=1000 --regid=1000 --clear-groups --inh-caps=-all env HOME=/tmp/user PATH="$PATH" "$@"; }
mkdir -p /tmp/user && chown 1000:1000 /tmp/user

if [ "$MODE" = record ]; then
  user bash /src/scripts/trace/record.sh /out/opaque.strace
  exit 0
fi

cd /src
echo "== build (Linux $(uname -m), $(strace -V | head -1))"
cargo build --release --locked -j "$JOBS" -p mascc-cli 2>&1 | tail -1
bins=$(cargo test --release --locked -j "$JOBS" -p mascc-conformance --test traced -p mascc-stig-git --lib --no-run --message-format=json 2>/dev/null |
  python3 -c 'import sys, json
for l in sys.stdin:
    m = json.loads(l)
    if m.get("reason") == "compiler-artifact" and m.get("executable") and m["target"]["name"] in ("traced", "mascc_stig_git"):
        print(m["executable"])')
export MASCC_BIN=/target/release/mascc
status=0
echo "== capabilities of the test user: $(user grep CapEff /proc/self/status)"
for b in $bins; do
  case "$b" in
    *mascc_stig_git*) echo "== mascc-stig-git trace (strace for real)"; user "$b" --include-ignored --test-threads 2 trace:: || status=1 ;;
    *) echo "== conformance tests/traced.rs (all, strace for real)"; user "$b" --include-ignored --test-threads 2 || status=1 ;;
  esac
done

if [ "$MODE" = overhead ]; then
  echo "== overhead: the Python SDK's tests, untraced and traced (3 runs each)"
  rm -rf /tmp/py && cp -r /src/sdk/python /tmp/py && chown -R 1000:1000 /tmp/py
  run() { user bash -c "cd /tmp/py && $1 >/dev/null 2>&1; echo \$?"; }
  py="PYTHONPATH=src MASCC_BIN=$MASCC_BIN /opt/venv/bin/python -m pytest -q -p no:cacheprovider tests"
  for i in 1 2 3; do
    for how in plain traced; do
      rm -rf /tmp/tr && mkdir -p /tmp/tr && chown 1000:1000 /tmp/tr
      cmd="$py"
      if [ "$how" = traced ]; then cmd="$MASCC_BIN trace exec --dir /tmp/tr -- '$py'"; fi
      s=$(date +%s.%N); code=$(run "$cmd"); e=$(date +%s.%N)
      size=$(du -sk /tmp/tr | cut -f1)
      echo "run $i $how: $(python3 -c "print(f'{$e - $s:.2f}')") s, exit $code, trace ${size} KiB"
    done
  done
  t=$(ls /tmp/tr/*.strace)
  s=$(date +%s.%N); "$MASCC_BIN" trace parse "$t" --cwd /tmp/py > /tmp/parsed.jsonl; e=$(date +%s.%N)
  echo "trace: $(wc -l < "$t") lines, parsed in $(python3 -c "print(f'{$e - $s:.2f}')") s: $(wc -l < /tmp/parsed.jsonl) file accesses, $(grep -c '"/tmp/py/' /tmp/parsed.jsonl) in the checkout"
  echo "== overhead: the hook"
  user env MASCC_BIN="$MASCC_BIN" python3 /src/scripts/trace/hook_overhead.py
fi
exit $status
