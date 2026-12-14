# Release builds for Linux

mascc (Multi-agent System Concurrency and Coordination) is a suite of concurrency and coordination tools for multi-agent systems, two independent tools, each usable alone: **stig**, coordination through the shared work, and **the board**, coordination through communication. Both tools are one program, `mascc`; this page is about building it for Linux machines that build nothing.

mascc is built from source with `cargo install` ([README.md](../README.md#get-started-with-stig)). A machine that runs agents but builds nothing,
such as a sandbox image (an E2B template) or a container, needs a Linux binary instead. `scripts/release-linux.sh`
builds one for each architecture and packs it. Nothing is published or uploaded: the archives stay in `dist/`.

```bash
scripts/release-linux.sh                     # x86_64 and aarch64, from a clean checkout
ARCHS=x86_64 scripts/release-linux.sh        # one architecture
FEATURES=postgres scripts/release-linux.sh   # with Postgres, for `mascc board serve --database postgres://...`
```

It writes:

| File | What |
|---|---|
| `dist/mascc-<version>-linux-x86_64.tar.gz` | `mascc-<version>-linux-x86_64/`: `mascc`, `LICENSE`, `BUILD-INFO` |
| `dist/mascc-<version>-linux-aarch64.tar.gz` | the same for aarch64 (arm64) |
| `dist/mascc-<version>-linux-<arch>-postgres.tar.gz` | with `FEATURES=postgres`: the same, built with Postgres (below) |
| `dist/SHA256SUMS` | the SHA-256 checksums of every archive in `dist/` (`sha256sum -c SHA256SUMS`) |

`BUILD-INFO` names the version, the commit (the full id), the target, the cargo features, the glibc the binary needs,
and the compiler.
`mascc --version` prints the same version and commit: `mascc 0.1.0 (9144ea25…)`. A harness that installs the binary
and the TypeScript or Python SDK from the same checkout can compare that commit with the one it packed the SDK from.

## What the build needs

- **The network: cargo only.** The script first runs `cargo fetch --locked`, which downloads the crates of
  `Cargo.lock` into `~/.cargo/registry`. Every build after that runs offline (`--offline --locked`). With
  `OFFLINE=1` the fetch is skipped, for a machine whose registry has them already.
- **A clean checkout.** The version names a commit, so uncommitted changes stop the script. `ALLOW_DIRTY=1` builds
  them anyway, and the commit then reads `<id>-dirty`.
- **In Docker** (`MODE=docker`, the default on macOS and on any machine that is not Linux): an image with Rust 1.90
  or later for each platform, already on the machine, because the script runs `docker run --pull never --network
  none`. The default is `rust:1.93.1-bookworm` (Debian 12). Pull it once per platform: `docker pull
  --platform linux/amd64 rust:1.93.1-bookworm` and `docker pull --platform linux/arm64 rust:1.93.1-bookworm`, or
  name another image with `IMAGE`, or with `IMAGE_X86_64` / `IMAGE_AARCH64` for one architecture. The architecture
  that is not the machine's own runs emulated (Rosetta or QEMU under OrbStack and Docker Desktop). That is slower, but
  it needs no cross toolchain.
- **On Linux** (`MODE=native`, the default there): cargo on the machine, building `--target
  <arch>-unknown-linux-gnu`. The machine's own architecture needs nothing more. The other one needs its Rust target
  (`rustup target add aarch64-unknown-linux-gnu`) and a C cross compiler on the PATH (`aarch64-linux-gnu-gcc`, or
  `x86_64-linux-gnu-gcc`; Debian: `gcc-aarch64-linux-gnu`), because SQLite and the tree-sitter grammars are C.

`JOBS` sets cargo's `-j`; `OUT` puts the archives in another directory; `KEEP=1` keeps the scratch directory.

## With Postgres

An ordinary build carries no database client, so `mascc board serve --database postgres://...` exits 1 saying it was
built without Postgres. `FEATURES=postgres` builds the binary with it (`cargo build --features postgres`), for a
board served from Postgres (docs/board.md, "Running a shared board on Postgres"):

```bash
FEATURES=postgres scripts/release-linux.sh   # dist/mascc-<version>-linux-{x86_64,aarch64}-postgres.tar.gz
```

The features follow the architecture in the archive's name and in its directory, and `BUILD-INFO` lists them all
(`features awareness board postgres`); a build without `FEATURES` keeps the plain name. The script checks that the
binary has the Postgres client in it. Everything else is the same: the Postgres client is pure Rust (rust-postgres,
TLS by rustls), so the binary needs no libpq and no OpenSSL, the build needs nothing more than the plain one, and the
binary needs the same glibc (2.34). Both builds can go to one `dist/`: `SHA256SUMS` covers every archive there.
`FEATURES` takes the extra features of `crates/cli` (today `postgres`), separated by spaces or commas.

## What the binary needs

- **glibc 2.34 or newer** for a build in the default image. Debian 12 itself has glibc 2.36, but the binary uses no
  symbol newer than `GLIBC_2.34`. `BUILD-INFO` names the minimum, read from the binary's symbols. So Ubuntu 22.04
  (glibc 2.35), Debian 12 and RHEL 9 run it. For an older system, build in an image with an older glibc:
  `IMAGE=rust:1.93.1-bullseye` gives Debian 11 (glibc 2.31).
- **git 2.38 or newer**, or 2.40 for the sync of a workspace with uncommitted changes. mascc checks it at start
  (spec/cli.md, "Requirements"). Ubuntu 22.04's git is 2.34: install a newer one for mascc.

## Installing it in an image

```dockerfile
COPY mascc-0.1.0-linux-x86_64.tar.gz /tmp/
RUN tar -xzf /tmp/mascc-0.1.0-linux-x86_64.tar.gz -C /tmp \
 && install -m 0755 /tmp/mascc-0.1.0-linux-x86_64/mascc /usr/local/bin/mascc \
 && mascc --version
```

For the board on Postgres, install the `-postgres` archive the same way and start the server with the database's
URL. A Postgres in the same compose network, without TLS of its own, needs `sslmode=disable` (or `prefer`) in the
URL, because a host that is not this machine gets `verify-full` by default (docs/board.md, "In a compose network"):

```yaml
services:
  postgres:
    image: postgres:16
    environment: { POSTGRES_USER: board, POSTGRES_PASSWORD: secret, POSTGRES_DB: mascc }
    healthcheck: { test: ["CMD", "pg_isready", "-U", "board", "-d", "mascc"], interval: 2s, retries: 30 }
  board:
    image: my-image-with-mascc-postgres
    environment:
      MASCC_BOARD_DATABASE: postgres://board:secret@postgres:5432/mascc?schema=board&sslmode=disable
      MASCC_HOME: /var/lib/mascc
    volumes: [board-home:/var/lib/mascc]   # the TLS pair and the project's signing key
    command: sh -c 'mascc board serve --project web --tls-init --tls-name board --key-init
      && exec mascc board serve --project web --listen 0.0.0.0:7443'
    depends_on: { postgres: { condition: service_healthy } }
volumes: { board-home: {} }
```

The server connects once at start and exits 1 when the database is not there yet, hence the health check (a plain
`depends_on` waits only for the container to start); compose's `restart: on-failure` does as well.

The SDKs are not part of these archives. The TypeScript SDK is built from `sdk/typescript` (`npm run build`, then
`npm pack`), and the Python SDK from `sdk/python` (`uv build`). Build them from the same commit.
