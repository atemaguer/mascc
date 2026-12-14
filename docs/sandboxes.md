# Sandboxes: a gateway as the only link out

mascc (Multi-agent System Concurrency and Coordination) is a suite of concurrency and coordination tools for multi-agent systems, two independent tools, each usable alone: **stig**, coordination through the shared work, and **the board**, coordination through communication. This page is about running stig's agents in sandboxes.

A **sandbox** is an isolated machine (a container, a VM) where an agent works. It has no network of its own. Its only
link to the outside is a **gateway** that you, the operator, run outside the sandboxes. stig's gateway is `mascc gateway`. It gives each sandbox one Unix socket, and on that
socket it relays two things and nothing else:

- **mascc's calls** (gRPC) to the coordinator, `mascc serve --listen` ([several-machines.md](several-machines.md)).
  The gateway sends them over TLS with **its own token**. It adds **the sandbox's identity** to each call: the user,
  the agent and the sandbox's id that you wrote in its configuration. The coordinator believes that identity only
  because the token is a gateway's token. What the sandbox says about itself (a token, a user, an agent, a machine) is
  dropped or replaced.
- **git fetch and push** to the shared remote of the sandbox's repository, through the git remote helper
  `git-remote-mascc` (remote URL `mascc::<socket>`). No other host and no other repository can be reached.

The gateway writes **every request** to a log file you name: time, sandbox, user, agent, the gRPC method or the git
service, the refs a push sent, and the result. That file is the monitored channel: mascc's warnings carry one agent's
code to another, so they are communication between agents, and they pass here.

The reference is [spec/grpc.md](../spec/grpc.md) ("Gateways").

## 1. On the coordinator

Set up the coordinator as in [several-machines.md](several-machines.md) §1 (`mascc serve --tls-init`,
`mascc workspace remote`, `mascc serve --listen …`). Then make a **gateway token**:

```bash
mascc serve --token-add gateway-1 --gateway
```

It prints the token. In `tokens.json` it is `{"<token>": {"user": "gateway-1", "role": "gateway"}}`. Give it to the
gateway only: with it, a caller can act as any user and agent that it names. Calls with an ordinary token never get
that power: the coordinator ignores identity metadata on them.

## 2. The gateway

Run the gateway outside the sandboxes, on a machine that reaches the coordinator and has the shared remote as a
directory (the coordinator's machine is the simple choice: `mascc workspace remote` prints the path). Write its
configuration, a JSON file:

```json
{
  "coordinator": "coordinator.example.org:7443",
  "ca": "/etc/mascc-gateway/coordinator-cert.pem",
  "token_file": "/etc/mascc-gateway/gateway.token",
  "log": "/var/log/mascc-gateway.log",
  "sandboxes": [
    {
      "id": "box-17",
      "user": "alice",
      "agent": "agent-17",
      "socket": "/run/mascc-gateway/box-17.sock",
      "remote": "/home/alice/.mascc/repos/shop-1a2b3c/remote.git"
    }
  ]
}
```

| Key | Meaning |
|---|---|
| `coordinator` | The coordinator's address, `<host>:<port>` (TLS). At the top for every sandbox, or in a sandbox. |
| `ca` | The coordinator's certificate (or its CA), PEM. Without it, the usual web roots are trusted. |
| `token_file` | A file with the gateway token in it. It must be private (`chmod 600`). |
| `log` | The log file. It is created private and appended to. |
| `sandboxes[].id` | The sandbox's id. At the coordinator it is the machine of the sandbox's workspaces. |
| `sandboxes[].user`, `agent` | Who works in the sandbox. |
| `sandboxes[].socket` | The socket the gateway makes for this sandbox. Mount it into the sandbox. |
| `sandboxes[].remote` | The shared remote, as a directory on the gateway's machine. Without it the sandbox has no git. |
| `sandboxes[].socket_mode` | The socket's file mode, as a string (default `"0600"`). Use `"0660"` or `"0666"` when the sandbox's user is another user. |

Names (id, user, agent) are letters, digits and `. _ - @ +`. Relative paths are taken from the configuration file's
directory. Then:

```bash
mascc gateway --config /etc/mascc-gateway/gateway.json
```

It says on stderr which sandboxes it serves and runs until it gets SIGINT or SIGTERM; then it removes its sockets.
Read the token file and the configuration again by restarting it.

## 3. The sandbox

Give the sandbox the socket, the mascc binary, and `git-remote-mascc` on its PATH (a link to the mascc binary is
enough: run as `git-remote-mascc`, mascc is the helper). For example with Docker:

```bash
docker run --network none \
  -v /run/mascc-gateway/box-17.sock:/run/mascc/gateway.sock \
  -v /opt/mascc:/opt/mascc:ro \
  my-agent-image
```

(Docker Desktop and OrbStack on macOS can't pass a socket of the Mac into a container. Run the gateway on Linux,
in the same Docker, and share its socket's directory through a volume: scripts/sandbox-container-check.sh does that.)

Inside the sandbox, make its workspace through the socket. The socket is both the coordinator's address and the git
remote:

```bash
ln -s /opt/mascc/mascc /usr/local/bin/mascc
ln -s /opt/mascc/mascc /usr/local/bin/git-remote-mascc
mascc workspace new --kind sandbox shop --gateway /run/mascc/gateway.sock --dir /work/shop
```

This clones the shared remote through the gateway, registers the clone with the coordinator, puts it on its branch
(`--branch`, default the name), and installs the agent's hooks (`--agent`, default `claude-code`). The workspace's kind
is `sandbox`: the coordinator gives that kind only to a clone registered through a gateway, and works in it only through
that gateway. (`mascc workspace join /work/shop --server unix:/run/mascc/gateway.sock --remote
mascc::/run/mascc/gateway.sock` does the same, without the check of the kind.)

No token and no CA are needed in the sandbox: the gateway has them. From here on everything is as in a joined clone
([several-machines.md](several-machines.md) §2): the hook never waits, events are forwarded in the background, warnings
come from the local cache, `mascc land` asks the coordinator to land, and `git fetch` and `git push` go through the
gateway. The workspace's machine is the sandbox's id, and its owner the configured user and agent, whatever the sandbox
says.

Rust SDK programs in the sandbox use the same address: `MASCC_SERVER=unix:/run/mascc/gateway.sock` (or what the
joined clone names). The Python and TypeScript SDKs do not yet: they take a `unix:` address for a coordinator on their
own machine, and name a workspace by its path, which the coordinator refuses from another machine.

Commands in the sandbox's clone: `mascc land` (with `--wait` for a deferred landing), `mascc prepare` and `mascc abort`
ask the coordinator through the gateway. `mascc workspace publish` sends what the hooks queued now.

**Traced access.** On Linux with strace in the sandbox, the sandbox traces its shell calls: run each shell command
through `mascc trace exec --` (for Claude Code: `CLAUDE_CODE_SHELL_PREFIX="mascc trace exec --"`) and the reads of
scripts and test runs are recorded like the agent's own reads ([tracing.md](tracing.md)). The traces go to the clone's
`.git/mascc-trace/`. `workspace new --json` says `"traced": true` when the sandbox has the tracer.
`MASCC_SANDBOX_TRACE=off` turns it off; without strace the sandbox works without it.

## 4. When the gateway is not there

- `git fetch` and `git push` fail at once with a message that says the gateway can't be reached, and that the operator
  must start it or mount its socket.
- The agent's hooks still answer at once. Their events wait in the clone, and are sent when the gateway (and the
  coordinator behind it) answers again. After 3 seconds without an answer, the agent is told once, as with a
  coordinator that is down.
- `mascc workspace publish` and `mascc land` fail with exit 1, naming the socket.

## 5. The log

One JSON object per line, written when the request ends:

```json
{"ts":"2026-11-25T21:51:46.356Z","ms":39,"sandbox":"box-17","user":"alice","agent":"agent-17","kind":"git","service":"git-receive-pack","refs":[{"ref":"refs/heads/main","old":"d6f0…","new":"2229…","result":"ok"}],"result":"ok"}
{"ts":"2026-11-25T21:51:47.002Z","ms":12,"sandbox":"box-17","user":"alice","agent":"agent-17","kind":"grpc","method":"/mascc.v1.Mascc/Forward","status":0,"result":"ok"}
```

- `kind`: `grpc` (with `method` and `status`, the gRPC status code), `git` (with `service`, and `refs` for a push:
  `result` is `ok` when the remote has the new value afterwards, else `refused`), or `refused` (a connection that was
  neither).
- `result`: `ok`, `error` (with `message`), or `cancelled` (the sandbox ended the call first, as a client that stops a
  watch does).

The log records who talked and what was asked, not the bodies of the calls. The warnings themselves are in the
coordinator's store (`notification` rows), by the same user and agent.

## 6. Trying it on one machine

The coordinator, the gateway and the sandboxes can all be on one machine. Each "sandbox" is then only a directory and
an environment: its own `HOME` and `MASCC_HOME`, `git-remote-mascc` on its `PATH`, and no `MASCC_SERVER`, token or CA.
In the repository's checkout:

```bash
GW=$(mktemp -d); mkdir "$GW/bin" "$GW/box-1"
ln -s "$(command -v mascc)" "$GW/bin/git-remote-mascc"
CA=$(mascc serve --tls-init)                            # the certificate's path
mascc serve --token-add gateway-1 --gateway > "$GW/gateway.token"; chmod 600 "$GW/gateway.token"
REMOTE=$(mascc workspace remote)                        # the shared remote's path
cat > "$GW/gateway.json" <<EOF
{"coordinator": "127.0.0.1:7443", "ca": "$CA", "token_file": "gateway.token", "log": "gateway.log",
 "sandboxes": [{"id": "box-1", "user": "alice", "agent": "agent-1", "socket": "box-1.sock", "remote": "$REMOTE"}]}
EOF
mascc serve --listen 127.0.0.1:7443 &
mascc gateway --config "$GW/gateway.json" &
env -u MASCC_SERVER HOME="$GW/box-1" MASCC_HOME="$GW/box-1/.mascc" PATH="$GW/bin:$PATH" \
  mascc workspace new --kind sandbox a --gateway "$GW/box-1.sock" --dir "$GW/box-1/a"
```

Run the agent in `$GW/box-1/a` with the same environment. The bench does the same for every agent: `mascc-bench sim --workspaces sandbox` (bench/README.md).

## 7. Not done yet

- The gateway does not limit which refs a sandbox may push: a sandbox can push to any branch of its repository's shared
  remote, as a joined clone can. The landing check is still the only way mascc moves the target, but a plain push to the
  target is not stopped here.
- What one user's agents see of another user's work is the coordinator's policy `warn.other_users` (`all`, `names`,
  `none`; [several-machines.md](several-machines.md) §4). A sandbox's user is the one its gateway names, so the
  setting applies to sandboxes as to any machine.
- A shared remote that is not a directory on the gateway's machine (a hosted git server) is not relayed.
- The Python and TypeScript SDKs don't treat a gateway's socket as a coordinator on another machine yet (§3).
