"""How a client finds the server of a repository's store, and starts one (shared by the sync and asyncio APIs).

- ``mascc store path --json``, run in the repository (the program: the ``mascc`` option, else ``MASCC_BIN``, else
  ``mascc`` on PATH), says where the state directory is, whether mascc is enabled there, and where the gRPC server
  listens (``grpcSocket``; spec/grpc.md "Transport"). ``create`` enables mascc when it is not (``mascc setup
  --no-hooks``, what the Rust SDK's ``open`` does).
- The address of the server is decided here only (``address_of``, ``remote_of``): the Unix socket of the repository's
  state directory, or a coordinator on another machine over TCP with TLS and a bearer token (the ``server``,
  ``token`` and ``ca`` options of ``open``, else ``MASCC_SERVER``, ``MASCC_TOKEN``, ``MASCC_CA``, else what a clone
  joined with ``mascc workspace join`` says). A coordinator on another machine is never started by a client.
- No server answers: ``mascc serve --exit-with <this pid>`` in the repository, detached. It exits 3 when another
  server serves the store already (connect to that one), 4 when mascc is not enabled.
"""

from __future__ import annotations

import io
import json
import os
import shlex
import shutil
import subprocess
import sys
import tempfile
from dataclasses import dataclass
from typing import IO, Any, Dict, List, Optional, Sequence, Tuple, Union

from .errors import ErrorCode, MasccConnectionError, MasccError

# What a socket address holds, less the final NUL.
SUN_PATH_MAX = 103 if sys.platform == "darwin" else 107
# `mascc serve`'s exit codes (spec/grpc.md, "Not enabled" and "another server").
EXIT_ANOTHER_SERVER = 3
EXIT_NOT_ENABLED = 4

Command = Union[str, Sequence[str], None]


def mascc_command(option: Command = None) -> List[str]:
    """The mascc command line: the option (a path, or a list of arguments), else ``MASCC_BIN`` (a path, or a command
    line split as a shell would), else ``mascc``."""
    if option is not None and not isinstance(option, str):
        return [str(a) for a in option]
    spec = option if option is not None else os.environ.get("MASCC_BIN")
    if not spec:
        return ["mascc"]
    if os.path.exists(spec):
        return [spec]
    return shlex.split(spec)


def _not_found(cmd: List[str]) -> MasccConnectionError:
    """The program is not there: the error says what was tried (a name on PATH, or a path) and where it came from."""
    prog = cmd[0]
    tried = prog if os.sep in prog else f"`{prog}` on PATH"
    if cmd == ["mascc"] and not os.environ.get("MASCC_BIN"):
        source = "the default: no `mascc` option, MASCC_BIN not set"
    elif os.environ.get("MASCC_BIN") and cmd == mascc_command(None):
        source = "from MASCC_BIN"
    else:
        source = "from the `mascc` option"
    return MasccConnectionError(
        f"the mascc program was not found: tried {tried} ({source}). Install mascc on PATH, or name it with the "
        "`mascc` option or MASCC_BIN"
    )


def _run(cmd: List[str], args: List[str], cwd: str) -> "subprocess.CompletedProcess[str]":
    try:
        return subprocess.run(cmd + args, cwd=cwd, stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=120)
    except FileNotFoundError:
        raise _not_found(cmd) from None


class Address:
    """Where the server listens: the one place a client decides it. A Unix socket (``unix``), or TCP with TLS and a
    bearer token (``tcp``: a coordinator on another machine).

    A socket path longer than a socket address holds is reached through a short symbolic link to its directory, in
    a private directory under /tmp, kept while a client uses the address (gRPC connects again by the same name)
    and removed by ``release``."""

    def __init__(self, path: str, tcp: Optional[Tuple[str, int]] = None, token: Optional[str] = None, ca: Optional[bytes] = None) -> None:
        self.path = path
        self.tcp = tcp
        self.token = token
        self.ca = ca
        self._tmp: Optional[str] = None

    @classmethod
    def unix(cls, path: str) -> "Address":
        return cls(os.path.abspath(path))

    @classmethod
    def remote(cls, server: str, token: Optional[str], ca: Optional[bytes]) -> "Address":
        """A coordinator on another machine: ``<host>:<port>`` (also ``https://``, ``tcp://``; IPv6 in brackets)."""
        s = server.strip()
        for prefix in ("https://", "tcp://", "tls://", "tcp:"):
            if s.startswith(prefix):
                s = s[len(prefix):]
                break
        s = s.rstrip("/")
        if s.startswith("["):
            host, _, port = s[1:].partition("]:")
        else:
            host, _, port = s.rpartition(":")
        if not host or not port.isdigit():
            raise MasccConnectionError(f"not a coordinator's address: {server} (<host>:<port>)")
        return cls(f"{host}:{port}", tcp=(host, int(port)), token=token, ca=ca)

    @property
    def is_tcp(self) -> bool:
        return self.tcp is not None

    def credentials(self) -> Any:
        """The channel's TLS credentials (TCP only): the server's certificate must be signed by ``ca``, else by the
        usual roots."""
        import grpc

        return grpc.ssl_channel_credentials(root_certificates=self.ca)

    def target(self) -> str:
        """The gRPC target (``unix:<path>``, or ``<host>:<port>``)."""
        if self.tcp is not None:
            host, port = self.tcp
            return f"[{host}]:{port}" if ":" in host else f"{host}:{port}"
        p = self.path
        if len(os.fsencode(p)) > SUN_PATH_MAX:
            if self._tmp is None or not os.path.isdir(self._tmp):
                self._tmp = tempfile.mkdtemp(prefix="mascc-", dir="/tmp")
                os.symlink(os.path.dirname(p), os.path.join(self._tmp, "d"))
            p = os.path.join(self._tmp, "d", os.path.basename(p))
        return "unix:" + p

    def metadata(self) -> Tuple[Tuple[str, Any], ...]:
        """Metadata every call carries for the address: over TCP, the bearer token. None for a Unix socket: its mode
        is the authentication."""
        if self.tcp is not None and self.token:
            return (("authorization", f"Bearer {self.token}"),)
        return ()

    def release(self) -> None:
        if self._tmp is not None:
            shutil.rmtree(self._tmp, ignore_errors=True)
            self._tmp = None

    def __str__(self) -> str:
        return self.path


@dataclass
class Location:
    repo: str
    """The directory given to ``open``, absolute."""
    state_dir: str
    socket: str
    """The gRPC socket (``grpcSocket``)."""


def address_of(loc: Location) -> Address:
    """The server's address for a location: the one place it is decided."""
    return Address.unix(loc.socket)


@dataclass
class Joined:
    """A clone of this machine joined to a coordinator on another machine (``mascc workspace join``): its root, its
    workspace id, and the coordinator, token and CA its config keeps."""

    root: str
    workspace_id: str
    server: Optional[str]
    token: Optional[str]
    ca: Optional[str]


def _config_value(text: str, section: str, key: str) -> Optional[str]:
    inside, found = False, None
    for raw in text.splitlines():
        line = raw.strip()
        if line.startswith("["):
            inside = line.strip("[]").strip().lower() == section
            continue
        if inside and "=" in line and not line.startswith(("#", ";")):
            k, _, v = line.partition("=")
            if k.strip().lower() == key:
                found = v.strip().strip('"')
    return found


def joined_at(path: str) -> Optional[Joined]:
    """The joined clone that contains ``path``, from its git config (no git process)."""
    d = os.path.abspath(path)
    while True:
        git = os.path.join(d, ".git")
        if os.path.isdir(git):
            try:
                with _open_text(os.path.join(git, "config")) as f:
                    text = f.read()
            except OSError:
                return None
            server = _config_value(text, "mascc", "server")
            ws = _config_value(text, "mascc", "workspace")
            if not server or not ws or _config_value(text, "mascc", "coordinator"):
                return None
            token = None
            try:
                with _open_text(os.path.join(git, "mascc-token")) as f:
                    token = f.read().strip() or None
            except OSError:
                pass
            ca = os.path.join(git, "mascc-ca.pem")
            return Joined(root=d, workspace_id=ws, server=server, token=token, ca=ca if os.path.exists(ca) else None)
        if os.path.exists(git):
            return None
        parent = os.path.dirname(d)
        if parent == d:
            return None
        d = parent


def _open_text(path: str) -> IO[str]:
    return io.open(path, encoding="utf-8")


@dataclass
class Remote:
    """The coordinator on another machine a client talks to."""

    address: Address


def remote_of(repo_dir: str, server: Optional[str], token: Optional[str], ca: Optional[str]) -> Optional[Remote]:
    """The coordinator on another machine for ``open``: its options, else ``MASCC_SERVER`` (``MASCC_TOKEN``,
    ``MASCC_CA``), else the one a joined clone at ``repo_dir`` names. None: the repository's own server."""
    joined = joined_at(repo_dir)
    server = server or os.environ.get("MASCC_SERVER") or (joined.server if joined else None)
    if not server or not server.strip():
        return None
    token = token or os.environ.get("MASCC_TOKEN") or (joined.token if joined else None)
    ca_path = ca or os.environ.get("MASCC_CA") or (joined.ca if joined else None)
    pem: Optional[bytes] = None
    if ca_path:
        try:
            with io.open(ca_path, "rb") as f:
                pem = f.read()
        except OSError as e:
            raise MasccConnectionError(f"the CA file {ca_path}: {e}") from None
    return Remote(address=Address.remote(server, token.strip() if token else None, pem))


def clone_state(root: str) -> Optional[Dict[str, Any]]:
    """A joined clone's state, as the coordinator's ``Publish`` call takes it (spec/grpc.md "Publishing without the
    mascc binary"): its HEAD and branch, a git bundle of the commits the target (as the clone fetched it) lacks, every
    file that differs from HEAD (``content`` absent: deleted), and an operation in progress. Only git runs here, never
    the mascc binary. None: the clone can't be read (not a git checkout, no commit)."""

    def git(*args: str) -> Optional[bytes]:
        try:
            r = subprocess.run(["git", *args], cwd=root, stdin=subprocess.DEVNULL, capture_output=True, timeout=60)
        except (OSError, subprocess.SubprocessError):
            return None
        return r.stdout if r.returncode == 0 else None

    def text(*args: str) -> Optional[str]:
        out = git(*args)
        return out.decode("utf-8", "replace").strip() if out is not None else None

    head = text("rev-parse", "--verify", "-q", "HEAD")
    if not head:
        return None
    branch = text("symbolic-ref", "-q", "--short", "HEAD") or None
    target = text("config", "--get", "mascc.target") or None
    base = f"refs/remotes/origin/{target}" if target and text("rev-parse", "--verify", "-q", f"refs/remotes/origin/{target}") else None
    not_base = ["--not", base] if base else []
    bundle: Optional[bytes] = None
    if (text("rev-list", "--count", "HEAD", *not_base) or "0") != "0":
        bundle = git("bundle", "create", "-", "HEAD", *not_base)
    status = git("status", "--porcelain=v1", "-z", "--untracked-files=all", "--no-renames")
    if status is None:
        return None
    files: List[Dict[str, Any]] = []
    for entry in status.split(b"\0"):
        if len(entry) < 4:
            continue
        rel = entry[3:].decode("utf-8", "surrogateescape")
        full = os.path.join(root, rel)
        if os.path.islink(full) or os.path.isdir(full):
            continue
        if os.path.isfile(full):
            try:
                with open(full, "rb") as f:
                    content = f.read()
            except OSError:
                continue
            files.append({"path": rel, "content": content, "executable": os.access(full, os.X_OK)})
        else:
            files.append({"path": rel})
    git_dir = os.path.join(root, ".git")
    merging: List[str] = []
    try:
        with open(os.path.join(git_dir, "MERGE_HEAD"), encoding="utf-8") as heads:
            merging = [line.strip() for line in heads if line.strip()]
    except OSError:
        pass
    rebasing = os.path.isdir(os.path.join(git_dir, "rebase-merge")) or os.path.isdir(os.path.join(git_dir, "rebase-apply"))
    busy = None
    for marker, name in (("MERGE_HEAD", "a merge"), ("CHERRY_PICK_HEAD", "a cherry-pick"), ("REVERT_HEAD", "a revert")):
        if os.path.exists(os.path.join(git_dir, marker)):
            busy = name
            break
    if rebasing:
        busy = "a rebase"
    reflog = ""
    if branch:
        reflog = text("reflog", "show", "-n", "200", "--date=unix", "--format=%H%x09%gd%x09%gs", f"refs/heads/{branch}") or ""
    return {"head": head, "branch": branch, "bundle": bundle, "files": files, "merging": merging, "rebasing": rebasing, "busy": busy, "reflog": reflog}


def locate(cmd: List[str], repo_dir: str, create: bool) -> Location:
    """The repository's state directory and the server's socket; enables mascc there if ``create``. Errors:
    ``not-a-repository``, ``not-enabled``."""
    repo = os.path.abspath(os.fspath(repo_dir))
    if not os.path.isdir(repo):
        raise MasccError(ErrorCode.NOT_A_REPOSITORY, f"not inside a git repository: {repo}")
    r = _run(cmd, ["store", "path", "--json"], repo)
    if r.returncode != 0:
        err = (r.stderr or r.stdout).strip()
        if "not inside a git repository" in err:
            raise MasccError(ErrorCode.NOT_A_REPOSITORY, f"not inside a git repository: {repo}")
        raise MasccError(ErrorCode.INTERNAL, f"mascc store path --json failed ({r.returncode}): {err}")
    try:
        info = json.loads(r.stdout)
        state_dir, sock, enabled = str(info["dir"]), str(info["grpcSocket"]), bool(info["enabled"])
    except (ValueError, KeyError, TypeError):
        raise MasccError(
            ErrorCode.INTERNAL, f"mascc store path --json answered {r.stdout.strip()!r}: this mascc is older than the SDK (it needs the gRPC service)"
        ) from None
    if not enabled:
        if not create:
            raise MasccError(ErrorCode.NOT_ENABLED, f"mascc is not enabled for {repo} (run `mascc setup`)")
        s = _run(cmd, ["setup", "--no-hooks"], repo)
        if s.returncode != 0 or not os.path.isdir(state_dir):
            raise MasccError(ErrorCode.INTERNAL, f"mascc setup --no-hooks failed ({s.returncode}): {(s.stderr or s.stdout).strip()}")
    return Location(repo=repo, state_dir=state_dir, socket=sock)


class Spawned:
    """A server this client started: its process and its stderr (an unnamed file, read when it exits early)."""

    def __init__(self, proc: "subprocess.Popen[bytes]", stderr: IO[bytes]) -> None:
        self.proc = proc
        self._stderr = stderr

    def exited(self) -> Optional[int]:
        return self.proc.poll()

    def stderr(self) -> str:
        try:
            self._stderr.seek(0)
            return self._stderr.read().decode("utf-8", "replace").strip()
        except (OSError, ValueError):
            return ""

    def another_serves(self) -> bool:
        """It exited because another server serves the store already (exit 3)."""
        return self.exited() == EXIT_ANOTHER_SERVER

    def failure(self, where: str) -> MasccError:
        if self.exited() == EXIT_NOT_ENABLED:
            return MasccError(ErrorCode.NOT_ENABLED, f"mascc is not enabled for the repository: {self.stderr()}")
        return MasccConnectionError(f"mascc serve exited {self.exited()} without serving {where}: {self.stderr()}")

    def release(self) -> None:
        try:
            self._stderr.close()
        except OSError:
            pass


def spawn_server(cmd: List[str], repo: str) -> Spawned:
    """``mascc serve --exit-with <this pid>`` in the repository, detached (its own session, no stdin or stdout): it
    exits when this process does, or when its socket is removed."""
    err = tempfile.TemporaryFile()
    try:
        proc = subprocess.Popen(
            cmd + ["serve", "--exit-with", str(os.getpid())],
            cwd=repo,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=err,
            start_new_session=True,
            close_fds=True,
        )
    except FileNotFoundError:
        err.close()
        raise _not_found(cmd) from None
    return Spawned(proc, err)


def no_server(where: str) -> MasccConnectionError:
    return MasccConnectionError(
        f"no mascc server answers at {where}: start one with `mascc serve` in the repository, or open with auto_start=True"
    )
