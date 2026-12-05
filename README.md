# comlink

Remote terminal for Android. Shell sessions run inside an agent on your server and survive client disconnects: close the app, switch networks, reconnect, and the session continues with the screen restored. A session holds windows, and a window holds split panes, each its own shell. When the agent or the server restarts, sessions come back with their screens and working directories; programs are started again.

Clients reach the agent over SSH. Self-hosted: no accounts, no third-party services, no telemetry.

## Server setup

Requirements: a Unix host with an SSH server, and Rust 1.88+ to build the agent.

1. Build `comlink-agent` and copy it to `~/.bin` (another directory: `make install PREFIX=$HOME/.local/bin`):

   ```sh
   git clone https://github.com/jedipunkz/comlink && cd comlink
   make install
   ```

2. Make sure that directory is in the `PATH` of non-interactive SSH sessions (check with `ssh me@server 'command -v comlink-agent'`). Otherwise set the full path as the agent command on the client: `--agent-command '/path/to/comlink-agent bridge'` in the CLI, "Agent command" in the app's host settings.
3. Add your client's public key to `~/.ssh/authorized_keys`.
4. On systemd hosts where logind kills user processes at logout (`KillUserProcesses=yes`), run `loginctl enable-linger` so programs keep running after you log out.

Nothing else: the first client connection runs `comlink-agent bridge` over SSH, which starts the daemon if needed. To update, pull and run `make reinstall`: it installs the new binary and stops the running daemon; sessions come back on the next connection and their programs are restarted.

### Daemon details

- The daemon listens only on a Unix socket in `~/.local/state/comlink/run/` (mode 0700; `/tmp/comlink-<uid>/` if the home path is too long for a socket). Its log is `daemon.log` in the same directory.
- Sessions (layout, screens, scrollback, working directories) are saved to `state/` in that directory every 10 s and when the daemon stops, and restored when it starts. The saved screens are plain text readable only by you. `comlink-agent daemon --no-restore` turns this off.
- A program can ask to be started with a different command after a restore, e.g. an AI agent continuing its conversation:

  ```sh
  comlink-agent resume-exec --resume 'claude --continue' -- claude
  ```

- To run the daemon yourself (e.g. under systemd) and for its options (shell, scrollback, pane limit): `comlink-agent daemon --help`.

## Android app

Requires Android 8.0 (API 26) or newer.

1. On the phone, open https://github.com/jedipunkz/comlink/releases/download/android-latest/comlink.apk and allow the browser to install unknown apps when asked. Opening the same URL again installs the latest build over the old one.
2. Choose how to log in, on the key screen (lock icon):
   - copy the device's public key and add it to `~/.ssh/authorized_keys` on the server, or
   - paste an existing private key, or
   - use a password.

   Keys and passwords are stored encrypted with a key held in Android Keystore.
3. Add a host (hostname, SSH port, user) and pick its key and/or password. Confirm the host key fingerprint on first connect.
4. Open a session. The `⋮` menu adds a window or splits the current pane; the tabs next to the host name switch between panes.

## Command-line client

```sh
cargo install --locked --path crates/comlink-cli   # from the cloned repository
```

```sh
comlink-cli --ssh me@server new --name work     # create + attach (detach: Ctrl-])
comlink-cli --ssh me@server list                # sessions and their panes
comlink-cli --ssh me@server attach 1            # the session's active pane
comlink-cli --ssh me@server attach 1 --pane 3
comlink-cli --ssh me@server split 1 --down      # split, attach to the new pane
comlink-cli --ssh me@server new-window 1        # new window in session 1
comlink-cli --ssh me@server kill-pane 3
comlink-cli --ssh me@server kill 1
```

- Target: `--ssh [user@]host[:port]` (or `-p PORT`). `export COMLINK_SSH=me@server` sets the default.
- Keys: ssh-agent (`$SSH_AUTH_SOCK`), then `~/.ssh/id_ed25519`, `id_ecdsa`, `id_rsa`; or `-i FILE`. Passphrase-protected key files work only through ssh-agent.
- Host keys: confirmed on first connection (type `yes`) and stored in `~/.config/comlink/known_hosts`. A changed host key is refused; delete its line to accept the new key.
- Without `--ssh`, the CLI uses the agent on the local machine.
- All commands and options: `comlink-cli --help`.

## Development

Design: [DESIGN.md](DESIGN.md). Building the Android app: [android/README.md](android/README.md).
