#!/bin/sh
# scripts/release.sh: build, package and check a mascc release; with --publish, publish it (docs/install.md).
#
#   scripts/release.sh <version> [--target <triple>]... [--build-only | --assemble] [--no-smoke]
#                      [--publish [--dry-run] [--tag-exists]]
#
# <version> must be the workspace's version (Cargo.toml [workspace.package]), and the checkout clean: the binaries
# name its commit. For each target (default: all four) it builds `mascc` (cargo build --release --locked, default
# features), checks it, and writes
#
#   dist/<version>/mascc-<version>-<target>.tar.gz    mascc, LICENSE, THIRD-PARTY-LICENSES, at the archive's root
#
# then, over the targets' archives, dist/<version>/SHA256SUMS and dist/<version>/manifest.json (its keys are a
# contract: docs/install.md "manifest.json"), and smoke-runs the x86_64 Linux binary in alpine and debian-slim
# containers (also the aarch64 one when docker runs arm64 images). Nothing is published without --publish.
#
# Targets and how they are built:
#   aarch64-apple-darwin, x86_64-apple-darwin   on macOS only: cargo --target, MACOSX_DEPLOYMENT_TARGET=11.0
#   x86_64-unknown-linux-musl, aarch64-unknown-linux-musl
#                                               fully static (musl, crt-static). On Linux, the machine's own
#     architecture builds natively (rustup's musl target and musl-gcc: Debian/Ubuntu's musl-tools); everything else
#     builds in a $MUSL_IMAGE container (default rust:1.93.1-alpine: Alpine's toolchain is musl, so the C of SQLite,
#     tree-sitter and ring needs no cross compiler) with --network none, the crates read-only from this machine's
#     cargo registry. A foreign architecture runs emulated (OrbStack, Docker Desktop: Rosetta or QEMU).
#
# Steps, for CI's per-target jobs and its assembling job (.github/workflows/release.yml):
#   --build-only   build and package the targets; no SHA256SUMS, manifest or smoke run
#   --assemble     build nothing: the archives of every target are in dist/<version>/ already; check them, write
#                  SHA256SUMS and manifest.json, smoke-run
#   --no-smoke     skip the docker smoke run (refused with --publish)
#   --publish      after every check passed: `gh release create v<version>` on the origin repository, its tag on the
#                  built commit, with the archives, SHA256SUMS, manifest.json and install.sh. Refused when the commit is not on
#                  origin/main, the tag or the release exists, gh is not logged in, or a target is missing.
#   --dry-run      with --publish: run the checks, print the gh command, run nothing that publishes
#   --tag-exists   with --publish: the tag v<version> exists already (a tag push started CI) and must name the
#                  built commit; the release must still not exist
#   --features postgres   build with Postgres (`mascc board serve --database postgres://...`), into
#                  dist/<version>-postgres/, archives mascc-<version>-<target>-postgres.tar.gz; never published
#
# Environment: CARGO_TARGET_DIR (default <checkout>/target: every target builds under it, and the script prints its
# size), KEEP_BUILD=1 (keep each target's build directory; by default it is deleted once the archive is made: the
# disk is tight), JOBS (cargo's -j), OFFLINE=1 (skip `cargo fetch`), MODE=docker (build the Linux targets in docker
# on Linux too), MUSL_IMAGE, SMOKE_IMAGES (default "alpine:3.21 debian:12-slim"), OUT (default <checkout>/dist).
# Needs: cargo and rustup, cargo-about 0.9 (`cargo install --locked cargo-about --features cli`), python3, docker (the
# smoke run, and the Linux targets on macOS), gh (--publish). Exit 0 when everything asked for was done and checked.
set -eu

ALL_TARGETS="aarch64-apple-darwin x86_64-apple-darwin x86_64-unknown-linux-musl aarch64-unknown-linux-musl"
usage() { sed -n '4,5p' "$0" | sed 's/^# *//' >&2; exit 2; }
fail() { echo "release: $*" >&2; exit 1; }
say() { echo "== $*"; }

root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"
[ -f Cargo.toml ] && [ -d crates/cli ] || fail "not a mascc checkout: $root"

version="" targets="" features="" step=all smoke=1 publish=0 dry=0 tag_exists=0
while [ $# -gt 0 ]; do
  case "$1" in
    --target) [ $# -ge 2 ] || usage; targets="$targets $2"; shift ;;
    --target=*) targets="$targets ${1#--target=}" ;;
    --build-only) step=build ;;
    --assemble) step=assemble ;;
    --no-smoke) smoke=0 ;;
    --publish) publish=1 ;;
    --dry-run) dry=1 ;;
    --tag-exists) tag_exists=1 ;;
    --features) [ $# -ge 2 ] || usage; features=$2; shift ;;
    --features=*) features=${1#--features=} ;;
    -h | --help) sed -n '2,44p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    -*) echo "release: unknown option $1" >&2; usage ;;
    *) [ -z "$version" ] || usage; version=$1 ;;
  esac
  shift
done
[ -n "$version" ] || usage
targets=${targets:-$ALL_TARGETS}
for t in $targets; do
  case " $ALL_TARGETS " in *" $t "*) ;; *) fail "unknown target $t (one of: $ALL_TARGETS)" ;; esac
done
[ "$dry" = 0 ] || [ "$publish" = 1 ] || fail "--dry-run goes with --publish"
[ "$tag_exists" = 0 ] || [ "$publish" = 1 ] || fail "--tag-exists goes with --publish"
if [ "$publish" = 1 ]; then
  [ "$smoke" = 1 ] || fail "--publish needs the smoke run (no --no-smoke)"
  [ "$step" != build ] || fail "--publish needs the archives assembled (not --build-only)"
  [ "$(echo "$targets" | wc -w)" -eq 4 ] || fail "--publish publishes every target (no --target)"
  [ -z "$features" ] || fail "--publish publishes the default build (no --features)"
fi

# ---- What is released: the workspace's version, at a clean commit.
ws_version=$(sed -n '/^\[workspace.package\]/,/^\[/s/^version *= *"\(.*\)"/\1/p' Cargo.toml)
[ "$version" = "$ws_version" ] || fail "version $version is not the workspace's ($ws_version, Cargo.toml [workspace.package])"
[ -z "$(git status --porcelain)" ] || fail "the checkout has uncommitted or untracked changes: a release names a commit (git status)"
commit=$(git rev-parse HEAD)
epoch=$(git show -s --format=%ct HEAD)
tag="v$version"
case "$features" in "") suffix="" ;; postgres) suffix=-postgres ;; *) fail "--features: only postgres (mascc-cli's extra cargo feature)" ;; esac
out=${OUT:-$root/dist}/$version$suffix
cargo_features=${features:+--features $features}
td=${CARGO_TARGET_DIR:-$root/target}
case "$td" in /*) ;; *) td=$root/$td ;; esac
jobs=${JOBS:+-j $JOBS}
smoke_images=${SMOKE_IMAGES:-alpine:3.21 debian:12-slim}
S=$(mktemp -d)
trap 'rm -rf "$S"' EXIT INT TERM
host_os=$(uname -s)
host_arch=$(uname -m)
[ "$host_arch" = arm64 ] && host_arch=aarch64
sha256() { if command -v sha256sum > /dev/null; then sha256sum "$1"; else shasum -a 256 "$1"; fi | cut -d' ' -f1; }
command -v python3 > /dev/null || fail "python3 is needed (archives, manifest)"
say "mascc $version at $commit; archives in $out; builds in $td"

# ---- --publish's refusals, checked first (and again before publishing): no build for a release that can't be made.
repo=$(git remote get-url origin 2>/dev/null | sed -n 's#.*github\.com[:/]\([^/]*/[^/]*\)$#\1#p' | sed 's/\.git$//')
refusals=""
refuse() { refusals="$refusals
  $*"; }
publish_checks() {
  refusals=""
  [ -n "$repo" ] || refuse "origin is not a GitHub repository ($(git remote get-url origin 2>/dev/null || echo none))"
  command -v gh > /dev/null || refuse "gh is not installed"
  gh auth status > /dev/null 2>&1 || refuse "gh is not logged in (gh auth login)"
  if git fetch -q origin main 2>/dev/null; then
    git merge-base --is-ancestor "$commit" refs/remotes/origin/main 2>/dev/null || refuse "commit $commit is not on origin/main (land it first)"
  else
    refuse "could not fetch origin main"
  fi
  remote_tag=$(git ls-remote origin "refs/tags/$tag^{}" "refs/tags/$tag" 2>/dev/null | awk '{print $1}' | tail -1)
  if [ "$tag_exists" = 1 ]; then
    [ "$remote_tag" = "$commit" ] || refuse "tag $tag on origin names ${remote_tag:-nothing}, not $commit"
  else
    [ -z "$remote_tag" ] || refuse "tag $tag exists on origin already"
    ! git rev-parse -q --verify "refs/tags/$tag" > /dev/null || refuse "tag $tag exists in this checkout already"
  fi
  if [ -n "$repo" ] && gh release view "$tag" --repo "$repo" > /dev/null 2>&1; then refuse "release $tag exists on $repo already"; fi
}
if [ "$publish" = 1 ]; then
  publish_checks
  if [ -n "$refusals" ]; then
    [ "$dry" = 1 ] || fail "refusing to publish:$refusals"
    echo "release: --publish would refuse (the dry run goes on):$refusals" >&2
  fi
fi

# ---- Build and package each target.
linux_mode() { # native or docker, for a musl target
  if [ "$host_os" = Linux ] && [ "${MODE:-native}" != docker ] && [ "${1%%-*}" = "$host_arch" ]; then echo native; else echo docker; fi
}

# The binary $1 of target $2: can this machine run it, and how (empty: it can't).
runner() {
  case "$2" in
    *-apple-darwin)
      [ "$host_os" = Darwin ] || return 0
      if [ "${2%%-*}" = "$host_arch" ]; then echo native
      elif arch -x86_64 /usr/bin/true 2> /dev/null; then echo rosetta; fi ;;
    *-linux-musl) [ "$host_os" = Linux ] && [ "${2%%-*}" = "$host_arch" ] && echo native ;;
  esac
  return 0
}
run_bin() { # <how> <binary> <args>...
  how=$1; shift
  if [ "$how" = rosetta ]; then arch -x86_64 "$@"; else "$@"; fi
}

licenses() { # <target> <file>
  {
    echo "THIRD-PARTY LICENSES of mascc $version ($1)"
    echo
    echo "The mascc binary links the Rust crates listed below (Cargo.lock at $commit, the target $1)."
    echo "mascc's own license is in LICENSE."
    echo
    # shellcheck disable=SC2086 # $cargo_features: empty, or --features and its value
    cargo about generate --locked --offline --fail -c scripts/release/about.toml -m crates/cli/Cargo.toml \
      $cargo_features --target "$1" scripts/release/about.hbs
  } > "$2" || fail "$1: cargo about generate failed (cargo install --locked cargo-about --features cli)"
}

# A deterministic archive: the three files at its root, owner root, the commit's time.
pack() { # <dir> <archive>
  python3 -I - "$1" "$2" "$epoch" <<'PY'
import gzip, io, os, sys, tarfile
src, dst, mtime = sys.argv[1], sys.argv[2], int(sys.argv[3])
buf = io.BytesIO()
with tarfile.open(fileobj=buf, mode="w", format=tarfile.PAX_FORMAT) as tar:
    for name in ("mascc", "LICENSE", "THIRD-PARTY-LICENSES"):
        path = os.path.join(src, name)
        info = tarfile.TarInfo(name)
        info.size = os.path.getsize(path)
        info.mtime = mtime
        info.mode = 0o755 if name == "mascc" else 0o644
        info.uid = info.gid = 0
        info.uname = info.gname = "root"
        with open(path, "rb") as f:
            tar.addfile(info, f)
with open(dst + ".tmp", "wb") as f:
    with gzip.GzipFile(filename="", mode="wb", fileobj=f, mtime=mtime, compresslevel=9) as gz:
        gz.write(buf.getvalue())
os.replace(dst + ".tmp", dst)
PY
}

build_target() {
  t=$1
  stage=$S/stage/$t
  mkdir -p "$stage" "$out"
  case "$t" in
    *-apple-darwin)
      [ "$host_os" = Darwin ] || fail "$t: builds on macOS only"
      rustup target list --installed | grep -qx "$t" || fail "$t: the Rust target is not installed (rustup target add $t)"
      say "$t: cargo build --release (macOS 11.0 and later)"
      # shellcheck disable=SC2086 # $jobs: empty, or -j and its value
      MACOSX_DEPLOYMENT_TARGET=11.0 MASCC_BUILD_REV=$commit SOURCE_DATE_EPOCH=$epoch CARGO_TARGET_DIR=$td \
        cargo build --release --locked --offline -q $jobs $cargo_features -p mascc-cli --target "$t" || fail "$t: the build failed"
      cp "$td/$t/release/mascc" "$stage/mascc"
      build_dir=$td/$t
      ;;
    *-linux-musl)
      if [ "$(linux_mode "$t")" = native ]; then
        rustup target list --installed | grep -qx "$t" || fail "$t: the Rust target is not installed (rustup target add $t)"
        command -v musl-gcc > /dev/null || fail "$t: no musl-gcc on PATH (Debian/Ubuntu: apt install musl-tools; or MODE=docker)"
        say "$t: cargo build --release (native, musl-gcc)"
        cc_var=$(echo "$t" | tr '-' '_')
        # shellcheck disable=SC2086
        env "CC_$cc_var=musl-gcc" MASCC_BUILD_REV="$commit" SOURCE_DATE_EPOCH="$epoch" CARGO_TARGET_DIR="$td" \
          cargo build --release --locked --offline -q $jobs $cargo_features -p mascc-cli --target "$t" || fail "$t: the build failed"
        cp "$td/$t/release/mascc" "$stage/mascc"
        build_dir=$td/$t
      else
        arch=${t%%-*}
        case "$arch" in x86_64) platform=linux/amd64 ;; aarch64) platform=linux/arm64 ;; esac
        img=${MUSL_IMAGE:-rust:1.93.1-alpine}
        command -v docker > /dev/null || fail "$t: needs docker (or a Linux $arch machine)"
        docker image inspect --platform "$platform" "$img" > /dev/null 2>&1 || {
          say "$t: docker pull --platform $platform $img"
          docker pull -q --platform "$platform" "$img" > /dev/null || fail "$t: could not pull $img for $platform"
        }
        build_dir=$td/docker-$t
        mkdir -p "$build_dir"
        cargo_home=${CARGO_HOME:-$HOME/.cargo}
        say "$t: cargo build --release in $img ($platform, --network none)"
        docker run --rm --pull never --platform "$platform" --network none \
          -v "$root":/src:ro \
          -v "$cargo_home/registry/index":/cargo/registry/index:ro \
          -v "$cargo_home/registry/cache":/cargo/registry/cache:ro \
          -v "$build_dir":/target \
          -e CARGO_HOME=/cargo -e CARGO_TARGET_DIR=/target -e MASCC_BUILD_REV="$commit" -e SOURCE_DATE_EPOCH="$epoch" \
          "$img" sh -c "cd /src && cargo build --release --locked --offline -q $jobs $cargo_features -p mascc-cli --target $t" \
          || fail "$t: the build failed"
        cp "$build_dir/$t/release/mascc" "$stage/mascc"
      fi
      ;;
  esac

  # What the binary is: its format and architecture, static for Linux; its version and commit where it runs here.
  kind=$(file -b "$stage/mascc")
  case "$t" in
    aarch64-apple-darwin) case "$kind" in *Mach-O*arm64*) ;; *) fail "$t: not an arm64 Mach-O binary: $kind" ;; esac ;;
    x86_64-apple-darwin) case "$kind" in *Mach-O*x86_64*) ;; *) fail "$t: not an x86_64 Mach-O binary: $kind" ;; esac ;;
    x86_64-unknown-linux-musl) case "$kind" in *ELF*x86-64*) ;; *) fail "$t: not an x86-64 ELF binary: $kind" ;; esac ;;
    aarch64-unknown-linux-musl) case "$kind" in *ELF*aarch64*) ;; *) fail "$t: not an aarch64 ELF binary: $kind" ;; esac ;;
  esac
  case "$t" in
    *-linux-musl) case "$kind" in *"statically linked"* | *"static-pie linked"*) ;; *) fail "$t: not static: $kind" ;; esac ;;
    *-apple-darwin)
      # Only the system's libraries (libSystem, the frameworks), which every macOS has.
      others=$(otool -L "$stage/mascc" | tail -n +2 | awk '{print $1}' | grep -v '^/usr/lib/\|^/System/Library/' || true)
      [ -z "$others" ] || fail "$t: links libraries macOS lacks: $others"
      kind="$kind; links $(otool -L "$stage/mascc" | tail -n +2 | awk '{print $1}' | sed 's#.*/##' | tr '\n' ' ')"
      ;;
  esac
  how=$(runner "$stage/mascc" "$t")
  if [ -n "$how" ]; then
    run_bin "$how" "$stage/mascc" version --json > "$S/$t.version.json" || fail "$t: mascc version --json failed"
    check_version_json "$S/$t.version.json" "$t"
    ran="ran here ($how)"
  else
    ran="does not run here (checked in the smoke run, or by its own CI job)"
  fi
  cp LICENSE "$stage/LICENSE"
  licenses "$t" "$stage/THIRD-PARTY-LICENSES"
  archive=$out/mascc-$version-$t$suffix.tar.gz
  pack "$stage" "$archive"
  echo "ok: $archive ($(wc -c < "$stage/mascc" | tr -d ' ') bytes; $kind; $ran)"
  if [ "${KEEP_BUILD:-}" != 1 ]; then rm -rf "$build_dir"; fi
}

# A `mascc version --json` output names this release: version, commit, target.
check_version_json() { # <file> <target>
  python3 -I - "$1" "$2" "$version" "$commit" <<'PY' || fail "$2: mascc version --json does not name this release"
import json, sys
f, target, version, commit = sys.argv[1:]
v = json.load(open(f))
bad = [f"{k} {v.get(k)!r}, not {w!r}" for k, w in (("version", version), ("commit", commit), ("target", target)) if v.get(k) != w]
if bad:
    print(f"release: {target}: mascc version --json says " + "; ".join(bad), file=sys.stderr)
    sys.exit(1)
PY
}

if [ "$step" != assemble ]; then
  if [ "${OFFLINE:-}" != 1 ]; then
    say "cargo fetch --locked (the only network the builds use)"
    cargo fetch --locked -q
  fi
  for t in $targets; do build_target "$t"; done
fi
if [ "$step" = build ]; then
  say "CARGO_TARGET_DIR $td: $(du -sh "$td" 2> /dev/null | cut -f1)"
  exit 0
fi

# ---- Assemble: check each archive, then SHA256SUMS and manifest.json.
say "checking the archives"
: > "$S/targets.tsv"
for t in $targets; do
  name=mascc-$version-$t$suffix.tar.gz
  [ -f "$out/$name" ] || fail "$t: no $out/$name (build it first)"
  python3 -I - "$out/$name" <<'PY' || fail "$t: $name does not hold exactly mascc, LICENSE and THIRD-PARTY-LICENSES at its root"
import sys, tarfile
with tarfile.open(sys.argv[1]) as tar:
    members = tar.getmembers()
names = sorted(m.name for m in members)
ok = names == ["LICENSE", "THIRD-PARTY-LICENSES", "mascc"] and all(m.isfile() for m in members)
ok = ok and next(m for m in members if m.name == "mascc").mode & 0o111
sys.exit(0 if ok else 1)
PY
  printf '%s\t%s\t%s\t%s\n' "$t" "$name" "$(sha256 "$out/$name")" "$(wc -c < "$out/$name" | tr -d ' ')" >> "$S/targets.tsv"
done
# The binary's own report (features, store schema, log format, min git): from one this machine runs, the others agree.
info=""
for t in $targets; do
  [ -n "$(runner x "$t")" ] || continue
  mkdir -p "$S/x/$t"
  tar -xzf "$out/mascc-$version-$t$suffix.tar.gz" -C "$S/x/$t" mascc
  run_bin "$(runner x "$t")" "$S/x/$t/mascc" version --json > "$S/x/$t.json" || fail "$t: mascc version --json failed"
  check_version_json "$S/x/$t.json" "$t"
  [ -n "$info" ] || info=$S/x/$t.json
done
[ -n "$info" ] || fail "none of the archives' binaries runs on this machine ($host_os $host_arch): nothing to read the features from"
(cd "$out" && cut -f2 "$S/targets.tsv" | while read -r f; do echo "$(sha256 "$f")  $f"; done) > "$out/SHA256SUMS"
python3 -I scripts/release/manifest.py "$info" "$S/targets.tsv" "$version" "$commit" "$out/manifest.json" \
  || fail "could not write manifest.json"
echo "ok: $out/SHA256SUMS"
echo "ok: $out/manifest.json"
# The installer, with this release as its default version (supertag.sh/mascc/install and /mascc/install/<version>
# redirect to this asset).
grep -qx 'RELEASE_DEFAULT_VERSION=""' install.sh || fail "install.sh has no RELEASE_DEFAULT_VERSION=\"\" line"
sed "s/^RELEASE_DEFAULT_VERSION=\"\"\$/RELEASE_DEFAULT_VERSION=\"$version\"/" install.sh > "$out/install.sh"
grep -qx "RELEASE_DEFAULT_VERSION=\"$version\"" "$out/install.sh" || fail "could not set install.sh's version"
echo "ok: $out/install.sh"

# ---- The smoke run: a Linux binary in bare containers, then with git: setup, a hook call, sync export.
smoke_one() { # <target> <image>
  t=$1 img=$2
  case "${t%%-*}" in x86_64) platform=linux/amd64 ;; aarch64) platform=linux/arm64 ;; esac
  docker image inspect --platform "$platform" "$img" > /dev/null 2>&1 || docker pull -q --platform "$platform" "$img" > /dev/null \
    || fail "smoke: could not pull $img for $platform"
  log=$S/smoke-$t-$(echo "$img" | tr ':/' '__').log
  docker run --rm --platform "$platform" -v "$out":/dist:ro -v "$S/smoke.sh":/smoke.sh:ro "$img" \
    sh /smoke.sh "mascc-$version-$t$suffix.tar.gz" "$commit" > "$log" 2>&1 \
    || { cat "$log" >&2; fail "smoke: $t in $img failed"; }
  python3 -I - "$log" "$info" <<'PY' || { cat "$log" >&2; fail "smoke: $t in $img: its features differ from the manifest's"; }
import json, sys
log, info = sys.argv[1:]
text = open(log).read()
got = json.loads(text.split("VERSION-JSON-BEGIN\n", 1)[1].split("VERSION-JSON-END", 1)[0])
sys.exit(0 if got["features"] == json.load(open(info))["features"] else 1)
PY
  echo "ok: smoke $t in $img: $(grep '^SMOKE ' "$log" | sed 's/^SMOKE //' | tr '\n' ';' | sed 's/;$//; s/;/; /g')"
}
if [ "$smoke" = 1 ]; then
  command -v docker > /dev/null || fail "smoke: needs docker (or --no-smoke)"
  cat > "$S/smoke.sh" <<'SMOKE'
set -eu
archive=$1 commit=$2
mkdir -p /m && tar -xzf "/dist/$archive" -C /m
[ "$(ls -A /m | sort | tr '\n' ' ')" = "LICENSE THIRD-PARTY-LICENSES mascc " ] || { echo "archive content: $(ls -A /m)"; exit 1; }
. /etc/os-release
echo "SMOKE image $PRETTY_NAME"
# Nothing installed: the binary runs on the bare image (it needs no library), and finds no git.
/m/mascc version --json > /tmp/bare.json
grep -q '"found": false' /tmp/bare.json || { cat /tmp/bare.json; echo "a git in the bare image?"; exit 1; }
echo "SMOKE bare: version --json ok, git found false"
if command -v ldd > /dev/null; then echo "SMOKE ldd: $(ldd /m/mascc 2>&1 | tr '\n' ' ')"; fi
/m/mascc setup --agent claude-code > /dev/null 2>/tmp/err && { echo "setup ran without git"; exit 1; }
echo "SMOKE setup without git: refused: $(cat /tmp/err)"
# Then git, which mascc needs (and nothing else).
if command -v apk > /dev/null; then apk add -q --no-cache git > /dev/null; else apt-get -qq update > /dev/null && apt-get -qq install -y --no-install-recommends git > /dev/null; fi
echo "SMOKE git: $(git --version)"
echo VERSION-JSON-BEGIN; /m/mascc version --json; echo VERSION-JSON-END
/m/mascc version --json | grep -q "\"commit\": \"$commit\"" || { echo "not commit $commit"; exit 1; }
export HOME=/tmp/home MASCC_HOME=/tmp/mascc-home
mkdir -p "$HOME" && cd /tmp && git init -q -b main r && cd r
git -c user.email=smoke@example.com -c user.name=smoke commit -q --allow-empty -m init
echo hello > README
/m/mascc setup --agent claude-code > /tmp/setup.out
echo "SMOKE setup: $(head -1 /tmp/setup.out | cut -c1-60)..."
printf '{"session_id":"smoke","hook_event_name":"PreToolUse","tool_name":"Read","tool_input":{"file_path":"/tmp/r/README"},"cwd":"/tmp/r"}' \
  | /m/mascc hook --agent claude-code > /tmp/hook.out
echo "SMOKE hook: exit 0"
/m/mascc sync export --out /tmp/batch.jsonl
head -1 /tmp/batch.jsonl | grep -q '"format":"mascc-log/1"' || { cat /tmp/batch.jsonl; exit 1; }
n=$(($(wc -l < /tmp/batch.jsonl) - 1))
[ "$n" -ge 1 ] || { echo "sync export: no entries"; exit 1; }
echo "SMOKE sync export: $n entries (mascc-log/1)"
SMOKE
  arm=0
  docker run --rm --platform linux/arm64 "${smoke_images%% *}" true > /dev/null 2>&1 && arm=1 || true
  for t in $targets; do
    case "$t" in
      x86_64-unknown-linux-musl) ;;
      aarch64-unknown-linux-musl) [ "$arm" = 1 ] || { echo "smoke: skipping $t (docker runs no linux/arm64 here)"; continue; } ;;
      *) continue ;;
    esac
    for img in $smoke_images; do smoke_one "$t" "$img"; done
  done
fi
say "CARGO_TARGET_DIR $td: $(du -sh "$td" 2> /dev/null | cut -f1)"

# ---- Publish.
[ "$publish" = 1 ] || { say "done: dist/$version (nothing published; --publish publishes)"; exit 0; }
publish_checks
assets=$(cut -f2 "$S/targets.tsv" | sed "s#^#$out/#" | tr '\n' ' ')
notes="mascc $version ($commit). Verify: sha256sum -c SHA256SUMS. manifest.json lists every archive with its sha256 and size (docs/install.md)."
set -- gh release create "$tag" --repo "$repo" --title "mascc $version" --notes "$notes"
if [ "$tag_exists" = 1 ]; then set -- "$@" --verify-tag; else set -- "$@" --target "$commit"; fi
# shellcheck disable=SC2086 # $assets: the archives' paths, without spaces
set -- "$@" $assets "$out/SHA256SUMS" "$out/manifest.json" "$out/install.sh"
if [ "$dry" = 1 ]; then
  echo "would run:"
  for a in "$@"; do case "$a" in *" "*) printf " '%s'" "$a" ;; *) printf ' %s' "$a" ;; esac; done; echo
  [ -z "$refusals" ] || fail "--publish would refuse:$refusals"
  exit 0
fi
[ -z "$refusals" ] || fail "refusing to publish:$refusals"
say "publishing $tag on $repo"
"$@"
echo "ok: published $tag on $repo"
