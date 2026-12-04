# comlink

Remote terminal for Android. Shell sessions run inside an agent on a remote host and survive client disconnects: close the app, switch networks, reconnect, and the session continues with the screen restored. Clients reach the agent over SSH.

Design: [DESIGN.md](DESIGN.md). Status: M1–M3 (agent, client core, SSH transport, CLI). The Android app is not implemented yet.

No telemetry. Self-hosted: no accounts, no third-party services.

## Crates

| Crate | Role |
|---|---|
| `crates/comlink-proto` | Wire protocol (postcard, length-prefixed frames) |
| `crates/comlink-agent` | Server: `daemon` (sessions, Unix socket) and `bridge` (SSH exec relay) |
| `crates/comlink-core` | Client library: SSH, connection, resume, reconnect, VT model |
| `crates/comlink-cli` | Command-line client |

## Build

Requires Rust 1.88+.

```sh
cargo build --release
cargo test --workspace                      # SSH tests are skipped
cargo test --workspace -- --include-ignored # also SSH tests; needs sshd + ssh-keygen
```

## Server setup

1. Install `comlink-agent` somewhere in the `PATH` that non-interactive SSH sessions see (e.g. `/usr/local/bin`), or pass the full path with `--agent-command` on the client.
2. Make sure your client's public key is in `~/.ssh/authorized_keys`.

Nothing else: the first client connection runs `comlink-agent bridge` over SSH, which starts `comlink-agent daemon` if needed. The daemon listens only on a Unix socket in `~/.local/state/comlink/run/` (mode 0700; `/tmp/comlink-<uid>/` if the home path is too long for a socket). Daemon log: `daemon.log` in that directory.

On systemd hosts where logind kills user processes at logout (`KillUserProcesses=yes`), enable lingering so sessions survive logging out: `loginctl enable-linger`.

To run the daemon yourself (e.g. under systemd): `comlink-agent daemon --help`.

## Client usage

```sh
comlink-cli --ssh me@server new --name work     # create + attach (detach: Ctrl-])
comlink-cli --ssh me@server:2222 list           # SSH port in the target ...
comlink-cli --ssh me@server -p 2222 list        # ... or with -p
comlink-cli --ssh me@server attach 1
comlink-cli --ssh me@server kill 1
export COMLINK_SSH=me@server                    # default target
```

- Keys: ssh-agent (`$SSH_AUTH_SOCK`), then `~/.ssh/id_ed25519`, `id_ecdsa`, `id_rsa`; or `-i FILE`. Passphrase-protected key files are only usable through ssh-agent.
- Host keys: confirmed on first connection (type `yes`) and stored in `~/.config/comlink/known_hosts`. A changed host key is refused; delete the line to accept a new key.
- Without `--ssh`, the CLI talks to the agent on the local machine (runs `comlink-agent bridge`; `--socket PATH` connects to a daemon socket directly).
