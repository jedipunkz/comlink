<p align="center">
  <img src="docs/assets/icon.png" alt="comlink icon" width="160">
</p>

<h1 align="center">comlink</h1>

<p align="center">
  📱 A remote terminal for Android whose shell sessions never die 🐚✨
</p>

<p align="center">
  <img alt="Rust agent" src="https://img.shields.io/badge/server-Rust-orange?logo=rust">
  <img alt="Android app" src="https://img.shields.io/badge/app-Kotlin%20%2B%20Compose-7F52FF?logo=kotlin&logoColor=white">
  <img alt="Transport" src="https://img.shields.io/badge/transport-SSH-2ea44f?logo=gnubash&logoColor=white">
  <img alt="Android 8.0+" src="https://img.shields.io/badge/Android-8.0%2B-3DDC84?logo=android&logoColor=white">
  <img alt="No telemetry" src="https://img.shields.io/badge/telemetry-none-lightgrey">
</p>

---

## 🌟 Why comlink?

comlink is two programs: a 🦀 **Rust agent** on your server and a 📱 **Android app** on your phone. The agent owns the shells; the app only shows them. That split is what makes it different from a plain SSH client:

| | What you get | How |
|---|---|---|
| 🔌 | **Sessions survive disconnects.** Close the app, lose signal, switch from Wi-Fi to LTE: the shell keeps running. Reconnect and the screen is restored. | Shells run in the agent daemon on the server, not in the SSH connection. |
| ♻️ | **Sessions come back after restarts.** When the agent or the whole server restarts, windows, panes, screens, scrollback and working directories are restored; programs are started again. | The daemon saves session state every 10 s and on stop. |
| 🔐 | **Nothing new to expose.** No extra port, no pairing service. If you can SSH to the host, comlink works. | The app connects over SSH and runs `comlink-agent bridge`; the daemon listens only on a local Unix socket. |
| 🪟 | **Windows and split panes**, tmux-style, on a phone. | A session holds windows; a window holds panes; each pane is its own shell. |
| 🧠 | **The same core everywhere.** SSH, protocol and terminal emulation are written once in Rust and shared by the Android app and the CLI. | `comlink-core`, exposed to Kotlin through UniFFI (`comlink-ffi`). |
| 🏠 | **Self-hosted.** No accounts, no third-party services, no telemetry. | Only your phone and your server are involved. |

### 🏗️ How it fits together

```
 📱 Android app                          🖥️ Your server
+---------------------+                +--------------------------------------+
| Kotlin + Compose UI |      SSH       | sshd                                 |
|        │ JNI        | -------------> |  └─ comlink-agent bridge (per conn.) |
| 🦀 Rust core        |                |        │ Unix socket                 |
| (SSH, protocol, VT) |                |        ▼                             |
+---------------------+                |  🦀 comlink-agent daemon             |
                                       |     ├─ session → window → pane (PTY) |
 💻 comlink-cli (same Rust core)       |     └─ saved state (restored on boot)|
                                       +--------------------------------------+
```

| Crate / directory | Role |
|---|---|
| `crates/comlink-agent` | 🖥️ Server: daemon that owns the shells, and the `bridge` that SSH runs |
| `crates/comlink-core` | 🧠 Client logic shared by the app and the CLI: SSH, protocol, terminal emulation |
| `crates/comlink-proto` | 📦 Wire protocol between client and agent |
| `crates/comlink-ffi` | 🔗 Bindings from the Rust core to Kotlin (UniFFI) |
| `crates/comlink-cli` | 💻 Command-line client |
| `android/` | 📱 Android app (Kotlin + Jetpack Compose) |

---

## 🚀 Quick start

1. 🖥️ [Install the agent on your server](#server-setup).
2. 📱 [Install the app on your phone](#android-app) and add the host.
3. 🐚 Open a session. Close the app whenever you like; the session waits for you.

---

<a id="server-setup"></a>

## 🖥️ Server setup

Requirements: a Unix host with an SSH server, and Rust 1.88+ to build the agent.

1. Build `comlink-agent` and copy it to `~/.bin` (another directory: `make install PREFIX=$HOME/.local/bin`):

   ```sh
   git clone https://github.com/jedipunkz/comlink && cd comlink
   make install
   ```

2. Make sure that directory is in the `PATH` of non-interactive SSH sessions (check with `ssh me@server 'command -v comlink-agent'`). Otherwise set the full path as the agent command on the client: `--agent-command '/path/to/comlink-agent bridge'` in the CLI, "Agent command" in the app's host settings.
3. Add your client's public key to `~/.ssh/authorized_keys`.
4. On systemd hosts where logind kills user processes at logout (`KillUserProcesses=yes`), run `loginctl enable-linger` so programs keep running after you log out.

✅ Nothing else: the first client connection runs `comlink-agent bridge` over SSH, which starts the daemon if needed.

🔄 To update, pull and run `make reinstall`: it installs the new binary and stops the running daemon; sessions come back on the next connection and their programs are restarted.

### ⚙️ Daemon details

- 📂 The daemon listens only on a Unix socket in `~/.local/state/comlink/run/` (mode 0700; `/tmp/comlink-<uid>/` if the home path is too long for a socket). Its log is `daemon.log` in the same directory.
- 💾 Sessions (layout, screens, scrollback, working directories) are saved to `state/` in that directory every 10 s and when the daemon stops, and restored when it starts. The saved screens are plain text readable only by you. `comlink-agent daemon --no-restore` turns this off.
- 🤖 A program can ask to be started with a different command after a restore, e.g. an AI agent continuing its conversation:

  ```sh
  comlink-agent resume-exec --resume 'claude --continue' -- claude
  ```

- 🛠️ To run the daemon yourself (e.g. under systemd) and for its options (shell, scrollback, pane limit): `comlink-agent daemon --help`.

---

<a id="android-app"></a>

## 📱 Android app

Requires Android 8.0 (API 26) or newer.

1. 📥 On the phone, open https://github.com/jedipunkz/comlink/releases/download/android-latest/comlink.apk and allow the browser to install unknown apps when asked. Opening the same URL again installs the latest build over the old one.
2. 🔑 Choose how to log in, on the key screen (lock icon):
   - copy the device's public key and add it to `~/.ssh/authorized_keys` on the server, or
   - paste an existing private key, or
   - use a password.

   Keys and passwords are stored encrypted with a key held in Android Keystore.
3. ➕ Add a host (hostname, SSH port, user) and pick its key and/or password. Confirm the host key fingerprint on first connect.
4. 🐚 Open a session. The `⋮` menu adds a window or splits the current pane; the tabs next to the host name switch between panes.

---

## 💻 Command-line client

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

- 🎯 Target: `--ssh [user@]host[:port]` (or `-p PORT`). `export COMLINK_SSH=me@server` sets the default.
- 🔑 Keys: ssh-agent (`$SSH_AUTH_SOCK`), then `~/.ssh/id_ed25519`, `id_ecdsa`, `id_rsa`; or `-i FILE`. Passphrase-protected key files work only through ssh-agent.
- 🛡️ Host keys: confirmed on first connection (type `yes`) and stored in `~/.config/comlink/known_hosts`. A changed host key is refused; delete its line to accept the new key.
- 🏠 Without `--ssh`, the CLI uses the agent on the local machine.
- 📖 All commands and options: `comlink-cli --help`.

---

## 🧑‍💻 Development

- 📐 Design: [DESIGN.md](DESIGN.md)
- 📱 Building the Android app: [android/README.md](android/README.md)
- 🔒 Security policy: [SECURITY.md](SECURITY.md)
