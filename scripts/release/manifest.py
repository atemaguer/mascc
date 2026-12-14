"""Write a release's manifest.json (scripts/release.sh; its shape is a contract: docs/install.md "manifest.json").

    python3 -I manifest.py <version.json> <targets.tsv> <version> <commit> <out>

<version.json>: `mascc version --json` of one of the release's binaries (store_schema, log_format, min_git, features);
<targets.tsv>: one line per archive, `<target>\t<file>\t<sha256>\t<size>`. crates/cli/tests/release_manifest.rs
checks the keys it writes.
"""
import json, sys
info_file, tsv, version, commit, dst = sys.argv[1:]
info = json.load(open(info_file))
targets = []
for line in open(tsv):
    t, f, sha, size = line.rstrip("\n").split("\t")
    targets.append({"target": t, "file": f, "sha256": sha, "size": int(size)})
targets.sort(key=lambda x: x["target"])
manifest = {
    "version": version,
    "commit": commit,
    "store_schema": info["store_schema"],
    "log_format": info["log_format"],
    "min_git": info["min_git"],
    "features": info["features"],
    "targets": targets,
}
with open(dst, "w") as f:
    json.dump(manifest, f, indent=2)
    f.write("\n")
