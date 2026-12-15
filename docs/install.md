# Installing mascc from a release

One release binary provides both tools in mascc (Multi-agent System Concurrency and Coordination). Run `mascc board` and `mascc task` to coordinate people and agents in a project. Use stig to track changes in Git workspaces. See [host requirements](#what-a-host-needs) before deploying or [build from source](../README.md#development).

The [GitHub release page](https://github.com/atemaguer/mascc/releases/latest) also carries `install.sh` if the short URL is unavailable. For persistent deployments record the commit and capabilities from `mascc version --json` and follow the [upgrade checklist](operations.md#upgrade-and-restore).

## What a release contains

A release is the GitHub Release `v<version>` of [atemaguer/mascc](https://github.com/atemaguer/mascc/releases), made
from one commit of `main`. Its assets:

| File | What |
|---|---|
| `mascc-<version>-aarch64-apple-darwin.tar.gz` | macOS on Apple silicon (macOS 11 or later) |
| `mascc-<version>-x86_64-apple-darwin.tar.gz` | macOS on Intel (macOS 11 or later) |
| `mascc-<version>-x86_64-unknown-linux-musl.tar.gz` | Linux x86_64: fully static (musl), runs on any distribution, glibc or not |
| `mascc-<version>-aarch64-unknown-linux-musl.tar.gz` | Linux aarch64 (arm64): the same |
| `SHA256SUMS` | the SHA-256 of each archive, as `sha256sum` writes them |
| `manifest.json` | the release as data: version, commit, what the binary speaks, every archive with its checksum and size |
| `install.sh` | the installer (below), set to install this release by default |

Each archive holds exactly three files, at its root (no directory):

- `mascc`: the executable, built with the default features (stig and the board; no Postgres client);
- `LICENSE`: mascc's license (MIT);
- `THIRD-PARTY-LICENSES`: the licenses of every Rust crate linked into that binary, with the crates under each,
  generated from `Cargo.lock` for that target (cargo-about). Redistributing the binary means redistributing this file
  with it (the MIT and Apache-2.0 notices require it).

The Linux binaries need no library at all: no glibc, no OpenSSL (TLS and gRPC are rustls with ring, tonic without
its default features), no libgit2. They run in a bare `alpine` or `debian:12-slim` container.

## The install script

On a machine of your own, `install.sh` does the steps of the next section for you: it picks this machine's archive,
downloads it and `SHA256SUMS` from the release, checks the archive's SHA-256, and puts `mascc` in `~/.local/bin`:

```sh
curl -fsSL https://supertag.sh/mascc/install | sh
curl -fsSL https://supertag.sh/mascc/install/0.1.0 | sh -s -- --dir /usr/local/bin
```

`supertag.sh/mascc/install` is the latest release's `install.sh` asset and `/mascc/install/<version>` that release's; each installs its own release unless `--version` (or `MASCC_VERSION`) names another; `--dir` (or `MASCC_INSTALL_DIR`) the
directory, which must be writable (the script never runs sudo). It needs `curl` or `wget`, `sha256sum` or `shasum`,
and `tar`. On a Mac with Apple silicon it installs the native binary even from a shell running under Rosetta. A host
that pins a version checks against `manifest.json` instead (below).

## Verifying a download

```sh
sha256sum -c SHA256SUMS --ignore-missing      # Linux; on macOS: shasum -a 256 -c SHA256SUMS --ignore-missing
tar -xzf mascc-0.1.0-x86_64-unknown-linux-musl.tar.gz
./mascc version --json                        # names the version and the commit of the release
```

A host that pins a release checks the archive against its own copy of `manifest.json` instead (below): the
archive's `sha256` and `size` there, then `mascc version --json`'s `version` and `commit` against the manifest's.

## manifest.json

Its shape is a contract: a host copies it (SuperTag keeps it as `mascc.lock`) and checks downloads against it. It is
exactly these keys, no more, and a later release adds none without a new major version:

```json
{
  "version": "0.1.0",
  "commit": "<the full id of the commit the binaries were built from>",
  "store_schema": 19,
  "log_format": "mascc-log/1",
  "min_git": "2.38",
  "features": ["attach-no-dir", "board", "..."],
  "targets": [
    { "target": "aarch64-apple-darwin", "file": "mascc-0.1.0-aarch64-apple-darwin.tar.gz", "sha256": "<hex>", "size": 12345678 }
  ]
}
```

- `version`, `commit`: as `mascc version --json` of every binary in the release says.
- `store_schema`, `log_format`, `min_git`, `features`: the same keys of `mascc version --json` (below).
- `targets`: one per archive, sorted by `target`: the Rust target triple, the archive's file name, its SHA-256
  (lowercase hex) and its size in bytes.

`crates/cli/tests/release_manifest.rs` checks these keys in what `scripts/release/manifest.py` (which
scripts/release.sh runs) writes.

## Pinning a version on a host

A host runs one mascc it chose, never "whatever `mascc` is on PATH". Either put the release's binary first on the
`PATH` of the processes that run mascc (agents' hooks run `mascc` from the `PATH` they inherit), or call it by its
absolute path and set `MASCC` (or the host's own setting) to that path for the code that starts it. SuperTag bundles
the binary in its own release archive, beside `supertag`, and runs that one.

At start, a host checks the binary it pinned:

```sh
mascc version --json
```

```json
{
  "version": "0.1.0",
  "commit": "<full id>",
  "built": "2026-12-14T21:02:58Z",
  "target": "x86_64-unknown-linux-musl",
  "store_schema": 19,
  "log_format": "mascc-log/1",
  "min_git": "2.38",
  "git": { "found": true, "version": "2.47.3", "ok": true },
  "features": ["attach-no-dir", "board", "..."]
}
```

`built` is the commit's time (or the build's `SOURCE_DATE_EPOCH`), so two builds of one commit say the same.
When `git.ok` is false, Git is missing or older than `min_git`. Repository operations require a supported version. Board and task commands still work. A host refuses to attach when `features` lacks a name it uses. `mascc --version` prints only
`mascc <version> (<commit>)`. The fields: [spec/cli.md](../spec/cli.md#mascc-version),
[spec/schemas/version.json](../spec/schemas/version.json).

## Features

Each name is one capability a host may depend on. A name is never renamed, and never reused for something else; the
version is the first release that has it. A build without a cargo feature (`--no-default-features`) lacks the names
that need it; the release binaries have every name below but `board-postgres`.

| Feature | Since | What the binary has |
|---|---|---|
| `attach-no-dir` | 0.1.0 | `workspace attach --no-dir [--root <path>]`: a work in a sandbox mascc can't read; the host supplies its state |
| `board` | 0.1.0 | the board: `mascc board serve` on the project's socket, and its client commands (post, reply, read, wait, ...) |
| `board-postgres` | 0.1.0 | `board serve --database postgres://...` (a build with the cargo feature `postgres` only) |
| `board-tasks` | 0.1.0 | `mascc task ...`: tasks, plans, claims, `task run` |
| `board-tcp` | 0.1.0 | `board serve --listen <host:port>` over TLS, every call with a token (`board token`) |
| `content-policy` | 0.1.0 | `--content full\|metadata` (attach, sync), `MASCC_SYNC_CONTENT`, the policy's `sync.content` |
| `events` | 0.1.0 | `mascc events [--since] [--follow]`: the repository's events in revision order |
| `findings` | 0.1.0 | `mascc findings --task <key> \| --all [--since <cursor>]`: the warnings queued for a work |
| `findings-hosts` | 0.1.0 | `findings --all --hosts`: other hosts' works too |
| `land-record` | 0.1.0 | `land --record <commit> --task <key>`: the host landed the work itself |
| `land-record-unknown-commit` | 0.1.0 | `land --record` of a commit not here yet (its full id, with `--target`): `pending` until it arrives |
| `shared-store` | 0.1.0 | `setup --store <dir>`, `MASCC_STORE`: one store for several repositories of one remote, made at its first use |
| `state` | 0.1.0 | `mascc state`: where a work stands against its target |
| `sync` | 0.1.0 | `mascc sync --once` and the daemon (transports `git` and `command`), `sync export` / `sync apply` |
| `sync-adopt` | 0.1.0 | `sync adopt --force`: continue a gone store's host log |
| `sync-have` | 0.1.0 | `sync --once --refs-out <dir> --have <commit>,...`: bundles without the remote's history |
| `sync-refs-in` | 0.1.0 | `sync --once --refs-in <bundle\|dir>`, `--refs-out <dir>`, `--ack <dir>`: the host moves the refs |
| `sync-refs-in-git-dir` | 0.1.0 | `sync --once --refs-in <git dir>`: a git directory whose refs mirror the remote's |
| `sync-remote-id` | 0.1.0 | `--remote-id <id>` (setup, sync), `MASCC_REMOTE_ID`, `sync remote-id <url>` |
| `task-handoff` | 0.1.0 | one task key is one work across hosts: another host's attach continues it; `workspace release --task` |
| `workspace-hold` | 0.1.0 | `workspace hold --task` / `workspace resume --task` |

`crates/cli/tests/cli.rs` checks that `mascc version --json` lists exactly the names this build supports and that
this table names every one.

## What a host needs

- **Board and task commands** run without Git. Applications that connect to an existing board through a client library can also run without a local `mascc` executable.
- **stig requires Git 2.38 or newer**, first on mascc's `PATH`. mascc's newest git requirement is `git merge-tree --write-tree`
  (git 2.38), for the sync, the candidate merge of `check`, `prepare` and `land`, and the branch summaries. With git
  2.40 or newer, the sync of a workspace with uncommitted changes uses `git merge-tree --merge-base`; 2.38 and 2.39
  get the same result another way. With an older git, or none, every stig command but `version`, `uninstall`,
  `test-status` and `store` refuses at start with one line (`mascc: mascc needs git 2.38 or newer (for `git
  merge-tree --write-tree`), and the git on PATH (/usr/bin/git) is 2.34.1; ...`, exit 1; `workspace attach`: exit 2),
  and the hook records nothing and says so once (spec/cli.md, "Requirements"). Debian 12's git is 2.39, Ubuntu
  24.04's 2.43, Alpine 3.21's 2.47, macOS's (Xcode 16) 2.39 or newer: enough. Ubuntu 22.04's git (2.34) is not.
- Nothing else: the binary is self-contained. Sandboxes whose agents mascc follows through a gateway don't need the
  binary at all ([sandboxes.md](sandboxes.md)).

## A build with Postgres

The release binaries carry no Postgres client: `mascc board serve --database postgres://...` exits 1 saying the
build has none. For a board kept in Postgres ([board.md](board.md), "Running a shared board on Postgres"), build
with the cargo feature `postgres`: `cargo build --release -p mascc-cli --features postgres`, or archives as a release
has them:

```sh
scripts/release.sh 0.1.0 --features postgres   # dist/0.1.0-postgres/mascc-0.1.0-<target>-postgres.tar.gz
```

The Postgres client is pure Rust (rust-postgres, TLS by rustls): the Linux binaries stay static. These archives are
never published; their `features` add `board-postgres`. Installed in an image:

```dockerfile
COPY mascc-0.1.0-x86_64-unknown-linux-musl-postgres.tar.gz /tmp/
RUN tar -xzf /tmp/mascc-0.1.0-x86_64-unknown-linux-musl-postgres.tar.gz -C /usr/local/bin mascc && mascc version
```

A Postgres in the same compose network without TLS of its own needs `sslmode=disable` (or `prefer`) in the URL
([board.md](board.md), "In a compose network").

## For maintainers: making a release

`scripts/release.sh <version>` builds, packages and checks a release on a Mac, without CI:

```sh
scripts/release.sh 0.1.0                       # dist/0.1.0/: the four archives, SHA256SUMS, manifest.json
scripts/release.sh 0.1.0 --publish --dry-run   # the checks --publish makes, and the gh command it would run
```

It refuses a version other than the workspace's (`Cargo.toml`, `[workspace.package]`) and a checkout with
uncommitted or untracked changes. For each target it runs `cargo build --release --locked`, checks the binary (its
architecture; Linux: statically linked; macOS: only the system's libraries; where it runs, that `mascc version --json`
names the version, the commit and the target), and packs it with `LICENSE` and `THIRD-PARTY-LICENSES` into a
deterministic archive (owner root, the commit's time). Then it writes `SHA256SUMS` and `manifest.json` and
smoke-runs the x86_64 Linux binary (and the aarch64 one where docker runs arm64 images) in `alpine:3.21` and
`debian:12-slim`: `mascc version --json` with nothing installed (no git found), `mascc setup` refused without git;
then with git (and nothing else): `mascc setup` in a new repository, a hook call, `mascc sync export`. Every target
builds under one `CARGO_TARGET_DIR` (default `target/`), whose size it prints; each target's build directory is
deleted once its archive is made (`KEEP_BUILD=1` keeps them).

- **macOS targets**: cargo on the Mac (`rustup target add aarch64-apple-darwin x86_64-apple-darwin`), for macOS 11
  and later. The x86_64 binary runs under Rosetta for the check, when Rosetta is installed.
- **Linux targets**: `*-unknown-linux-musl`, built in a `rust:1.93.1-alpine` container (docker; OrbStack or Docker
  Desktop on a Mac), with `--network none` and the crates read-only from `~/.cargo/registry` after `cargo fetch`. Why
  musl in Alpine rather than cargo-zigbuild: Alpine's own toolchain is musl, so the C in the build (SQLite,
  tree-sitter, ring) compiles with Alpine's gcc and links statically without a cross compiler or zig to install; the
  same image builds both architectures (the other one emulated by Rosetta or QEMU), and the smoke run needs docker
  anyway. On Linux (CI), the machine's own architecture builds natively with rustup's musl target and `musl-gcc`
  (`apt install musl-tools`); `MODE=docker` uses the container there too.
- **Needs**: rustup and cargo, `cargo-about` 0.9 (`cargo install --locked cargo-about --features cli`), python3,
  docker, and `gh` (logged in) to publish.

`--publish` publishes, after every check above passed: `gh release create v<version>` on the origin repository, its
tag on the built commit, with the four archives, `SHA256SUMS` and `manifest.json`. It refuses when the commit is not
on `origin/main`, when the tag or the release exists already, when gh is not logged in, or with `--target`,
`--features` or `--no-smoke`. `--dry-run` makes the same checks and prints the gh command instead of running it.

### Rehearse without publishing

After the workflow is on the default branch, choose **Actions → Release → Run workflow** on the candidate ref. Manual runs have no publication step, even on a tag. The workflow runs CI, builds four native archives, assembles the manifest and checksums, smoke-tests Linux, installs the assembled candidate with a local download fixture, rejects a damaged update and exercises recovery and a ten-minute board soak. Inspect the `release-evidence` artifact for manifest, checksums and resource samples. Review all jobs before tagging.

On Apple silicon, run `scripts/release.sh 0.1.0 --target aarch64-apple-darwin --no-smoke` from a clean checkout, then `scripts/release/rehearse.sh dist/0.1.0`. Substitute the current workspace version. This covers one archive. Docker smoke tests require Linux archives.

**Cutting a release** (CI does the building): bump `version` in `Cargo.toml`'s `[workspace.package]` (and
`docs/changelog.md`), land it on `main`, then tag that commit and push the tag:

```sh
git tag v0.1.0 <the landed commit> && git push origin v0.1.0
```

The tag starts `.github/workflows/release.yml`: one job per target on GitHub's runners (`macos-15`, `macos-15-intel`,
`ubuntu-24.04`, `ubuntu-24.04-arm`), each running `scripts/release.sh <version> --target <t> --build-only`, then one
job that runs `scripts/release.sh <version> --assemble --publish --tag-exists`: it checks the archives, writes
`SHA256SUMS` and `manifest.json`, smoke-runs the Linux binary, checks that the tag is the workspace's version and on
`main`, and creates the GitHub Release. `scripts/release.sh <version> --publish` on a Mac is the fallback when CI
can't.
