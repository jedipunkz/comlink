# comlink

Remote terminal for Android. Shell sessions run inside an agent on a remote host and survive client disconnects: close the app, switch networks, reconnect, and the session continues with the screen restored.

Design: [DESIGN.md](DESIGN.md). Status: M1/M2 (agent, client core, CLI). The Android app is not implemented yet.

## Crates

| Crate | Role |
|---|---|
| `crates/comlink-proto` | Wire protocol (postcard over WebSocket binary frames) |
| `crates/comlink-agent` | Server daemon: PTY sessions, ring buffer, snapshots |
| `crates/comlink-core` | Client library: connection, resume, reconnect, VT model |
| `crates/comlink-cli` | Desktop client for testing |

## Build

Requires Rust 1.88+.

```sh
cargo build --release
cargo test --workspace
```

## Usage

On the server:

```sh
./target/release/comlink-agent            # listens on 127.0.0.1:7443
```

The agent accepts loopback addresses only, because authentication is not implemented yet (M3). From another machine, use an SSH tunnel:

```sh
ssh -N -L 7443:127.0.0.1:7443 user@server
```

On the client:

```sh
comlink-cli new --name work               # create + attach
comlink-cli list
comlink-cli attach 1                      # detach with Ctrl-]
comlink-cli kill 1
comlink-cli --url ws://127.0.0.1:7443 list  # or set COMLINK_URL
```

Run `comlink-agent --help` for options (shell, scrollback size, session limit).
