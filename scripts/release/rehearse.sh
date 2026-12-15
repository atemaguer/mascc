#!/bin/sh
# Exercise the generated installer without putting a candidate on GitHub.
set -eu
dir=$(cd "$1" && pwd)
rev=$(git rev-parse HEAD)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
trap 'exit 1' INT TERM
python3 -I - "$dir" "$rev" <<'PY'
import hashlib, json, pathlib, sys
root = pathlib.Path(sys.argv[1])
manifest = json.loads((root / "manifest.json").read_text())
assert manifest["commit"] == sys.argv[2]
checks = {name: sha for sha, name in (line.split() for line in (root / "SHA256SUMS").read_text().splitlines())}
assert checks and len(checks) == len(manifest["targets"])
for item in manifest["targets"]:
    archive = root / item["file"]
    assert archive.stat().st_size == item["size"]
    assert hashlib.sha256(archive.read_bytes()).hexdigest() == item["sha256"] == checks[archive.name]
PY
# Only the transport is stubbed. Run the exact distributed shell script.
cat > "$tmp/curl" <<'SH'
#!/bin/sh
set -eu
while [ "$1" != -o ]; do shift; done
case "$3" in
    "https://github.com/atemaguer/mascc/releases/download/v$VERSION/"*) ;;
    *) exit 2 ;;
esac
cp "$ASSETS/${3##*/}" "$2"
if [ "${CORRUPT:-}" = yes ] && [ "${3##*/}" != SHA256SUMS ]; then
    echo damaged >> "$2"
fi
SH
chmod +x "$tmp/curl"
export ASSETS="$dir" VERSION="${dir##*/}" PATH="$tmp:$PATH"
unset MASCC_VERSION
sh "$dir/install.sh" --dir "$tmp/bin"
"$tmp/bin/mascc" version --json | python3 -I -c 'import json,sys; info=json.load(sys.stdin); m=json.load(open(sys.argv[1])); assert all(info[k]==m[k] for k in ("version","commit","store_schema","log_format","features","min_git"))' "$dir/manifest.json"
cp "$tmp/bin/mascc" "$tmp/good"
if CORRUPT=yes sh "$dir/install.sh" --dir "$tmp/bin" > "$tmp/error" 2>&1; then exit 1; fi
grep -q 'checksum mismatch' "$tmp/error"
cmp "$tmp/good" "$tmp/bin/mascc"
scripts/first-run.sh "$tmp/bin/mascc"
