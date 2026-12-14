#!/usr/bin/env bash
# File-access tracing in a Linux container (spec/hooks.md §11, docs/tracing.md). Not part of the default test run.
#
#   scripts/trace/container-test.sh              # build mascc for Linux, run the tracing tests that need strace
#   scripts/trace/container-test.sh --overhead   # also measure: the Python SDK's tests with and without tracing,
#                                                # and the hook's time with and without a trace
#   scripts/trace/container-test.sh --record F   # record the strace fixture of crates/stig/lang/tests/traced.rs into F
#
# Needs Docker (OrbStack works). The image (scripts/trace/Dockerfile) is built once, with the network; the test
# container runs with --network none and --rm, as an unprivileged user, with Docker's default capabilities: strace
# traces the processes it starts itself, which needs no capability (no --cap-add SYS_PTRACE) where the seccomp profile
# allows ptrace (Docker 19.03 and later on Linux 4.8 and later). The crates come from ~/.cargo/registry (read-only);
# the build is kept in the Docker volume mascc-trace-target (remove it with `docker volume rm mascc-trace-target`).
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
case "$(uname -m)" in
  arm64 | aarch64) platform=linux/arm64 ;;
  *) platform=linux/amd64 ;;
esac
image=mascc-trace-test:1
mode=test
record=""
while [ $# -gt 0 ]; do
  case "$1" in
    --overhead) mode=overhead ;;
    --record) mode=record; record=$2; shift ;;
    *) echo "usage: $0 [--overhead | --record <file>]" >&2; exit 2 ;;
  esac
  shift
done
if ! docker image inspect "$image" >/dev/null 2>&1; then
  docker build --platform "$platform" -t "$image" "$here"
fi
out=$(mktemp -d)
trap 'rm -rf "$out"' EXIT
docker run --rm --network none --platform "$platform" \
  -v "$root":/src:ro \
  -v "$HOME/.cargo/registry/cache":/registry/cache:ro -v "$HOME/.cargo/registry/index":/registry/index:ro \
  -v mascc-trace-target:/target -v "$out":/out \
  -e MODE="$mode" -e JOBS="${JOBS:-4}" \
  "$image" bash /src/scripts/trace/inside.sh
if [ "$mode" = record ]; then
  cp "$out/opaque.strace" "$record"
  echo "recorded $record"
fi
