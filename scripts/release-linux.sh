#!/bin/sh
# scripts/release-linux.sh: release builds of mascc for Linux, x86_64 and aarch64 (docs/release.md).
#
# Run it from a clean mascc checkout. For each architecture it builds `mascc` with `cargo build --release --locked`
# and packs it, with the license and a BUILD-INFO file, into
#
#   dist/mascc-<version>-linux-<arch>.tar.gz      (arch: x86_64, aarch64)
#   dist/mascc-<version>-linux-<arch>-postgres.tar.gz   (with FEATURES=postgres: the features follow the arch)
#   dist/SHA256SUMS                               (every archive of dist/, this run's and earlier ones')
#
# Nothing is published, and the only network it uses is cargo's: `cargo fetch --locked` first (skip it with
# OFFLINE=1 when the crates are already in ~/.cargo/registry), then every build is offline.
#
# Two ways to build, chosen by MODE:
#
#   docker (the default on a machine that is not Linux): each architecture in a container of IMAGE (default
#     rust:1.93.1-bookworm: the binary needs glibc 2.34) for linux/amd64 or linux/arm64, with --network none and --pull never (the
#     image must be on this machine: `docker pull --platform linux/amd64 rust:1.93.1-bookworm`, and the same for
#     linux/arm64). The crates come read-only from this machine's ~/.cargo/registry. A foreign architecture runs
#     emulated (OrbStack, Docker Desktop: Rosetta or QEMU), which is slower but needs no cross toolchain.
#   native (the default on Linux): cargo on this machine, `--target <arch>-unknown-linux-gnu`. This machine's own
#     architecture needs nothing more; the other one needs its Rust target (`rustup target add ...`) and a C cross
#     compiler on PATH (`aarch64-linux-gnu-gcc` or `x86_64-linux-gnu-gcc`, e.g. Debian's gcc-aarch64-linux-gnu):
#     SQLite and the tree-sitter grammars are C.
#
# Environment: ARCHS (default "x86_64 aarch64"), MODE (docker | native), IMAGE (IMAGE_X86_64, IMAGE_AARCH64: another
# image for one architecture), FEATURES (cargo features of mascc-cli beyond the default ones, space- or
# comma-separated; today only `postgres`, for `mascc board serve --database postgres://...`), OUT (default dist),
# JOBS (cargo's -j),
# OFFLINE=1,
# ALLOW_DIRTY=1 (build uncommitted changes: the version then names the commit with -dirty), KEEP=1 (keep the scratch
# directory). Exit 0 when every architecture was built and checked.
set -eu

root=$(pwd)
[ -f "$root/Cargo.toml" ] && [ -d "$root/crates/cli" ] || { echo "run it from a mascc checkout" >&2; exit 2; }
archs=${ARCHS:-"x86_64 aarch64"}
image=${IMAGE:-rust:1.93.1-bookworm}
out=${OUT:-$root/dist}
case "$(uname -s)" in Linux) mode=${MODE:-native} ;; *) mode=${MODE:-docker} ;; esac
case "$mode" in docker | native) ;; *) echo "MODE is docker or native, not $mode" >&2; exit 2 ;; esac
for a in $archs; do
  case "$a" in x86_64 | aarch64) ;; *) echo "unknown architecture $a (x86_64 or aarch64)" >&2; exit 2 ;; esac
done
# The extra features, sorted and without repeats: cargo's --features takes them with commas, the archive's name with
# dashes (mascc-<version>-linux-<arch>-postgres). The default features (awareness, board) are always in.
features=$(echo "${FEATURES:-}" | tr -s ', ' '\n' | sed '/^$/d' | sort -u | tr '\n' ' ' | sed 's/ $//')
extra=$(sed -n '/^\[features\]/,/^\[/s/^\([a-z0-9_-]*\) *=.*/\1/p' "$root/crates/cli/Cargo.toml" | grep -vx 'default\|awareness\|board' | tr '\n' ' ')
for f in $features; do
  case " $extra" in *" $f "*) ;; *) echo "FEATURES: no extra feature $f in mascc-cli (there are: $extra)" >&2; exit 2 ;; esac
done
cargo_features=${features:+--features $(echo "$features" | tr ' ' ',')}
suffix=${features:+-$(echo "$features" | tr ' ' '-')}

rev=$(git rev-parse HEAD)
if [ -n "$(git status --porcelain --untracked-files=no)" ]; then
  [ "${ALLOW_DIRTY:-}" = 1 ] || { echo "the checkout has uncommitted changes: commit them, or ALLOW_DIRTY=1" >&2; exit 2; }
  rev="$rev-dirty"
fi
version=$(sed -n '/^\[workspace.package\]/,/^\[/s/^version *= *"\(.*\)"/\1/p' "$root/Cargo.toml")
[ -n "$version" ] || { echo "no version in Cargo.toml's [workspace.package]" >&2; exit 2; }

S=$(mktemp -d)
cleanup() { if [ "${KEEP:-}" = 1 ]; then echo "kept: $S"; else rm -rf "$S"; fi; }
trap cleanup EXIT INT TERM
fail() { echo "FAIL: $*" >&2; exit 1; }
jobs=${JOBS:+-j $JOBS}

if [ "${OFFLINE:-}" != 1 ]; then
  echo "== cargo fetch --locked (the only network access)"
  cargo fetch --locked -q
fi
mkdir -p "$out"

# Build one architecture; the binary ends at $S/<arch>/mascc, what it needs of glibc in $S/<arch>/glibc.
build_docker() {
  a=$1
  case "$a" in
    x86_64) platform=linux/amd64 img=${IMAGE_X86_64:-$image} ;;
    aarch64) platform=linux/arm64 img=${IMAGE_AARCH64:-$image} ;;
  esac
  docker image inspect --platform "$platform" "$img" > /dev/null 2>&1 \
    || fail "no image $img for $platform on this machine: docker pull --platform $platform $img (or name another with IMAGE_$(echo "$a" | tr '[:lower:]' '[:upper:]'))"
  mkdir -p "$S/$a/target"
  echo "== $a: cargo build in $img ($platform, --network none)"
  docker run --rm --pull never --platform "$platform" --network none \
    -v "$root":/src:ro \
    -v "$HOME/.cargo/registry/index":/cargo/registry/index:ro \
    -v "$HOME/.cargo/registry/cache":/cargo/registry/cache:ro \
    -v "$S/$a/target":/target -e CARGO_HOME=/cargo -e CARGO_TARGET_DIR=/target -e MASCC_BUILD_REV="$rev" \
    "$img" sh -c '
      set -eu
      cd /src && cargo build --release --offline --locked -q '"$jobs $cargo_features"' -p mascc-cli
      [ "$(uname -m)" = "'"$a"'" ] || { echo "built on $(uname -m), not '"$a"'" >&2; exit 1; }
      /target/release/mascc --version > /target/version
      objdump -T /target/release/mascc | grep -o "GLIBC_[0-9.]*" | sort -t. -k2,2n -k3,3n | tail -1 > /target/glibc
      rustc --version > /target/rustc' || fail "$a: the build failed"
  cp "$S/$a/target/release/mascc" "$S/$a/mascc"
  for f in version glibc rustc; do cp "$S/$a/target/$f" "$S/$a/$f"; done
  rm -rf "$S/$a/target"
}

build_native() {
  a=$1
  triple="$a-unknown-linux-gnu"
  if [ "$a" != "$(uname -m)" ]; then
    cc="$a-linux-gnu-gcc"
    command -v "$cc" > /dev/null || fail "$a: no C cross compiler $cc on PATH (or build with MODE=docker)"
    rustup target list --installed 2>/dev/null | grep -qx "$triple" || fail "$a: the Rust target $triple is not installed (rustup target add $triple)"
    up=$(echo "$triple" | tr 'a-z-' 'A-Z_')
    export "CARGO_TARGET_${up}_LINKER=$cc" "CC_$(echo "$triple" | tr '-' '_')=$cc" "AR_$(echo "$triple" | tr '-' '_')=$a-linux-gnu-ar"
  fi
  echo "== $a: cargo build --target $triple"
  mkdir -p "$S/$a"
  # shellcheck disable=SC2086 # $jobs, $cargo_features: empty, or the flag and its value
  MASCC_BUILD_REV="$rev" CARGO_TARGET_DIR="$S/target" cargo build --release --offline --locked -q $jobs $cargo_features -p mascc-cli --target "$triple" || fail "$a: the build failed"
  cp "$S/target/$triple/release/mascc" "$S/$a/mascc"
  if [ "$a" = "$(uname -m)" ]; then "$S/$a/mascc" --version > "$S/$a/version"; else echo "mascc $version ($rev)" > "$S/$a/version"; fi
  objdump=objdump
  command -v "$a-linux-gnu-objdump" > /dev/null && objdump="$a-linux-gnu-objdump"
  "$objdump" -T "$S/$a/mascc" | grep -o "GLIBC_[0-9.]*" | sort -t. -k2,2n -k3,3n | tail -1 > "$S/$a/glibc" || echo unknown > "$S/$a/glibc"
  rustc --version > "$S/$a/rustc"
}

for a in $archs; do
  if [ "$mode" = docker ]; then build_docker "$a"; else build_native "$a"; fi
  grep -q "($rev)" "$S/$a/version" || fail "$a: the binary says $(cat "$S/$a/version"), not commit $rev"
  case "$(file -b "$S/$a/mascc" 2>/dev/null || true)" in
    *ELF*x86-64*) [ "$a" = x86_64 ] || fail "$a: an x86-64 binary" ;;
    *ELF*aarch64*) [ "$a" = aarch64 ] || fail "$a: an aarch64 binary" ;;
    "") ;;
    *) fail "$a: not a Linux ELF binary: $(file -b "$S/$a/mascc")" ;;
  esac
  # A build with Postgres has its client in it; one without says so when given --database (mascc-board-server).
  for f in $features; do
    case "$f" in
      postgres) if grep -aq "this mascc is built without Postgres" "$S/$a/mascc"; then fail "$a: built with FEATURES=postgres, but the binary has no Postgres client"; fi ;;
    esac
  done
  if [ "$mode" = docker ]; then how="in $img"; else how="on $(uname -s) $(uname -m)"; fi
  name="mascc-$version-linux-$a$suffix"
  mkdir -p "$S/pkg/$name"
  cp "$S/$a/mascc" "$S/pkg/$name/mascc"
  cp "$root/LICENSE" "$S/pkg/$name/LICENSE"
  cat > "$S/pkg/$name/BUILD-INFO" <<END
mascc $version
commit $rev
target $a-unknown-linux-gnu
features awareness board${features:+ $features}
needs glibc $(sed 's/GLIBC_//' "$S/$a/glibc") or newer, and git 2.38 or newer (2.40 for the sync of uncommitted changes)
built with $(cat "$S/$a/rustc") ($how)
END
  tar -C "$S/pkg" -czf "$out/$name.tar.gz" "$name"
  echo "ok: $out/$name.tar.gz ($(wc -c < "$S/$a/mascc" | tr -d ' ') bytes; $(cat "$S/$a/version"); needs $(cat "$S/$a/glibc"))"
done

# Every archive in $out, so that a build with FEATURES after one without (or one architecture after the other) keeps
# the earlier archives' sums.
(cd "$out" && set -- mascc-*-linux-*.tar.gz && if command -v sha256sum > /dev/null; then sha256sum "$@"; else shasum -a 256 "$@"; fi) > "$S/SHA256SUMS"
mv "$S/SHA256SUMS" "$out/SHA256SUMS"
echo "ok: $out/SHA256SUMS"
