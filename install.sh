#!/bin/sh
# Install mascc from a GitHub release: picks this machine's archive, checks its SHA-256 against the release's
# SHA256SUMS, and puts `mascc` in a directory on your PATH.
#
#   curl -fsSL https://supertag.sh/mascc/install | sh
#   curl -fsSL https://supertag.sh/mascc/install/0.1.0 | sh
#   curl -fsSL https://supertag.sh/mascc/install | sh -s -- --dir /usr/local/bin
#
# Options (or the environment variables beside them):
#   --version <x.y.z>   MASCC_VERSION       the release to install (default: the release this installer came with;
#                                           from a checkout, the latest)
#   --dir <path>        MASCC_INSTALL_DIR   where to put `mascc` (default: ~/.local/bin)
#
# What it runs: uname, curl or wget, sha256sum or shasum, tar, mkdir, mv. Nothing with sudo: choose a --dir you
# can write. More: docs/install.md.
set -eu

REPO="atemaguer/mascc"
# Set by scripts/release.sh in the copy attached to a release: the version that installer installs by default.
RELEASE_DEFAULT_VERSION=""
version="${MASCC_VERSION:-$RELEASE_DEFAULT_VERSION}"
dir="${MASCC_INSTALL_DIR:-$HOME/.local/bin}"

say() { printf '%s\n' "$*"; }
fail() { printf 'mascc install: %s\n' "$*" >&2; exit 1; }

while [ $# -gt 0 ]; do
  case "$1" in
    --version) [ $# -ge 2 ] || fail "--version needs a value"; version="$2"; shift 2 ;;
    --version=*) version="${1#*=}"; shift ;;
    --dir) [ $# -ge 2 ] || fail "--dir needs a value"; dir="$2"; shift 2 ;;
    --dir=*) dir="${1#*=}"; shift ;;
    -h|--help)
      say "Install mascc from a GitHub release of $REPO."
      say "  --version <x.y.z>  (MASCC_VERSION)      the release to install; default: ${RELEASE_DEFAULT_VERSION:-the latest}"
      say "  --dir <path>       (MASCC_INSTALL_DIR)  where to put mascc; default: ~/.local/bin"
      exit 0 ;;
    *) fail "unknown option: $1 (try --help)" ;;
  esac
done
version="${version#v}"

# This machine's release target.
os="$(uname -s)"
arch="$(uname -m)"
case "$os" in
  Darwin)
    # A shell under Rosetta says x86_64 on Apple silicon: take the native binary.
    if [ "$arch" = "x86_64" ] && [ "$(sysctl -n hw.optional.arm64 2>/dev/null || echo 0)" = "1" ]; then arch=arm64; fi
    case "$arch" in
      arm64|aarch64) target="aarch64-apple-darwin" ;;
      x86_64) target="x86_64-apple-darwin" ;;
      *) fail "no release for macOS on $arch" ;;
    esac ;;
  Linux)
    case "$arch" in
      x86_64|amd64) target="x86_64-unknown-linux-musl" ;;
      aarch64|arm64) target="aarch64-unknown-linux-musl" ;;
      *) fail "no release for Linux on $arch" ;;
    esac ;;
  *) fail "no release for $os (macOS and Linux only; build from source: cargo install --path crates/cli)" ;;
esac

if command -v curl >/dev/null 2>&1; then
  fetch() { curl -fsSL --proto '=https' --tlsv1.2 -o "$2" "$1"; }
  latest() { curl -fsSLI --proto '=https' --tlsv1.2 -o /dev/null -w '%{url_effective}' "https://github.com/$REPO/releases/latest"; }
elif command -v wget >/dev/null 2>&1; then
  # Every URL here is https; BusyBox wget (Alpine) has no --https-only, so it's passed only where it exists.
  https_only=""
  if wget --help 2>&1 | grep -q -- '--https-only'; then https_only="--https-only"; fi
  # shellcheck disable=SC2086 # $https_only: empty or one flag
  fetch() { wget -q $https_only -O "$2" "$1"; }
  # shellcheck disable=SC2086
  latest() { wget -q $https_only -S -O /dev/null "https://github.com/$REPO/releases/latest" 2>&1 | sed -n 's/^ *[Ll]ocation: *//p' | tail -n 1 | tr -d '\r'; }
else
  fail "needs curl or wget"
fi
if command -v sha256sum >/dev/null 2>&1; then
  sha256() { sha256sum "$1" | cut -d' ' -f1; }
elif command -v shasum >/dev/null 2>&1; then
  sha256() { shasum -a 256 "$1" | cut -d' ' -f1; }
else
  fail "needs sha256sum or shasum to check the download"
fi

if [ -z "$version" ]; then
  url="$(latest)" || fail "could not find the latest release of $REPO"
  version="${url##*/tag/v}"
  case "$version" in
    ''|*/*) fail "could not find the latest release of $REPO (got: $url)" ;;
  esac
fi

file="mascc-$version-$target.tar.gz"
base="https://github.com/$REPO/releases/download/v$version"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT INT TERM

say "Installing mascc $version ($target) into $dir"
fetch "$base/$file" "$tmp/$file" || fail "could not download $base/$file"
fetch "$base/SHA256SUMS" "$tmp/SHA256SUMS" || fail "could not download $base/SHA256SUMS"
want="$(awk -v f="$file" '{ n = $2; sub(/^\*/, "", n) } n == f { print $1 }' "$tmp/SHA256SUMS")"
[ -n "$want" ] || fail "SHA256SUMS has no line for $file"
got="$(sha256 "$tmp/$file")"
[ "$got" = "$want" ] || fail "checksum mismatch for $file: expected $want, got $got"

tar -xzf "$tmp/$file" -C "$tmp" mascc || fail "could not unpack $file"
mkdir -p "$dir" || fail "could not create $dir"
chmod 755 "$tmp/mascc"
mv -f "$tmp/mascc" "$dir/mascc" || fail "could not write $dir/mascc (choose another --dir)"

say "Installed: $("$dir/mascc" --version 2>/dev/null || echo "$dir/mascc")"

# mascc needs git 2.38 or later at run time.
if ! command -v git >/dev/null 2>&1; then
  say "Note: mascc needs git 2.38 or later, and there is no git on PATH."
fi
case ":$PATH:" in
  *":$dir:"*) ;;
  *) say "Note: $dir is not on your PATH. Add it, for example:"
     say "  echo 'export PATH=\"$dir:\$PATH\"' >> ~/.profile" ;;
esac
say "Next: run \`mascc setup\` in a repository (README.md: Get started)."
