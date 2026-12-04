# comlink — Design Document

Status: Draft v0.3 (M1–M3 implemented, see §17)
Date: 2026-12-04

Changes from v0.2:

- Transport is SSH instead of TLS/WebSocket with custom pairing (§6, §7).
- New: activity detection and notifications (§8).
- New: sessions survive agent restarts via per-session holder processes (§5.6).
- New: clipboard integration via OSC 52 (§9).
- New: explicit no-telemetry, self-hosted policy (§2.1).
- New: scripting interface for scripts and AI agents (§10).

## 1. Overview

comlink is a remote terminal system for Android.

- **Agent (server)**: runs on a remote host. It owns shell processes (PTYs) and keeps them alive independently of any client and across restarts of the agent itself.
- **App (frontend)**: an Android application that renders the terminal, sends input, and notifies the user when a session needs attention.

Core properties:

1. **Sessions survive client disconnects.** Killing the app, losing the network, or switching from Wi-Fi to LTE does not kill the shell. Reconnecting resumes the same session with the screen restored.
2. **Sessions survive agent restarts.** Upgrading or crashing the agent daemon does not kill the shell.
3. **The phone tells you when a session needs you.** A finished command or a program waiting for input raises a notification.

```
+------------------+                     +-------------------------------------------+
|  Android app     |   SSH (port N)      |  Remote host                              |
|                  | ------------------> |  sshd                                     |
|  Kotlin UI       |   exec channel:     |   └─ comlink-agent bridge   (per conn.)   |
|  (Compose)       |   comlink-agent     |        │ Unix socket                      |
|      │ JNI       |   bridge            |        ▼                                  |
|  Rust core       |                     |  comlink-agent daemon  (registry, proto)  |
|  (SSH, protocol, |   length-prefixed   |        │ Unix sockets                     |
|   VT, activity)  |   postcard frames   |        ▼                                  |
+------------------+                     |  comlink-agent holder × N  (PTY + VT)     |
                                         +-------------------------------------------+
```

## 2. Goals and Non-Goals

### 2.1 Goals

1. Persistent shell sessions on the server, detached from the client lifecycle and from the agent daemon's lifecycle.
2. Fast, lossless resume after disconnect (scrollback + current screen restored).
3. Tolerate mobile network conditions: high latency, packet loss, IP changes.
4. Multiple sessions per agent; multiple devices per user.
5. Secure by default by reusing SSH: no new network-facing service, no passwords stored by comlink.
6. Activity detection: know which sessions are working, waiting for the user, or done.
7. Rust for the agent and for shared client logic.
8. **No telemetry.** No analytics, crash reporting, usage tracking or "phone home" of any kind, in the agent or the app. Nothing is sent anywhere except to the user's own server.
9. **Self-hosted.** No accounts and no required third-party service. Everything runs on hardware the user controls: their server (agent) and their phone (app). Distribution: source, release binaries, and an APK installable without Google Play (F-Droid compatible build).

### 2.2 Non-Goals (v1)

- Replacing SSH for general use (no port forwarding, no SFTP, no X11).
- iOS or desktop GUI clients (the Rust core keeps this possible later).
- Multi-user agent (one agent runs as one Unix user).
- Local-echo prediction (mosh-style). Considered for a later version (see §14).
- Keeping processes alive across an OS reboot (impossible for a userspace tool; see §5.6.4).
- Built-in VPN or overlay network support. comlink works over any network that can reach sshd.

## 3. Language Choice

| Component | Language | Reason |
|---|---|---|
| Agent | Rust | Async I/O (tokio), PTY handling, single static binary. |
| Client core (SSH, protocol, VT emulation, reconnect, activity) | Rust | Shared, testable on desktop, reusable for future clients. |
| Android UI | Kotlin + Jetpack Compose | See below. |

A pure-Rust Android UI is possible but costly:

- IME (soft keyboard) integration, composing text, and accessibility require Android framework APIs (`InputConnection`, `AccessibilityNodeInfo`). From Rust these are reachable only through JNI with large boilerplate.
- Lifecycle (foreground service, notifications, background restrictions) is Java/Kotlin API surface.
- Rust UI toolkits on Android (egui, Slint, etc.) have weak IME support, which is critical for a terminal.

The Rust core is exposed to Kotlin via **UniFFI** (generated bindings, `.so` built with `cargo-ndk`). Kotlin is a thin layer: rendering, input, notifications, lifecycle.

## 4. Components

### 4.1 Repository Layout

```
comlink/
├── Cargo.toml              # workspace
├── crates/
│   ├── comlink-proto/      # wire protocol types + codec (shared)
│   ├── comlink-agent/      # one binary: daemon, holder, bridge subcommands
│   ├── comlink-core/       # client core: SSH, connection, resume, VT, activity
│   ├── comlink-cli/        # desktop client for testing
│   └── comlink-ffi/        # UniFFI bindings for comlink-core
├── android/                # Gradle project (Kotlin, Compose) (planned)
└── DESIGN.md
```

### 4.2 Agent (`comlink-agent`)

One binary with three roles. Runs as a normal user; never requires root.

| Subcommand | Lifetime | Role |
|---|---|---|
| `comlink-agent daemon` | Long-running, one per user | Client protocol, session registry, activity aggregation. Restartable at any time without losing sessions. |
| `comlink-agent holder` | One per session, lives as long as the session | Owns the PTY master, child process, ring buffer and VT model (§5.6). Started by the daemon. |
| `comlink-agent bridge` | One per client connection | Started by sshd through the SSH exec channel. Connects stdin/stdout to the daemon's Unix socket. Starts the daemon if it is not running. |

Runtime directory: `~/.local/state/comlink/run/` (`/tmp/comlink-<uid>/` if that socket path would exceed the Unix socket limit). Mode `0700`, owned by the user; checked before use through a descriptor opened with `O_NOFOLLOW`, and every ancestor must be owned by root or the user and not writable by others unless sticky. The lock file, the log and the socket are created relative to that descriptor.

- Not `$XDG_RUNTIME_DIR`: logind deletes it when the user's last login session ends, and it is unset in some contexts (`UsePAM no`, cron, `su`). A daemon and a bridge that disagree on the directory, or a directory that vanishes, lead to a second daemon and unreachable sessions.
- The daemon checks every 10 s that its socket and lock file are still the files it created (device and inode). If they were removed, it re-creates them. If another daemon has taken the directory over, it logs an error and keeps running, so its sessions are not killed.
- On systemd hosts with `KillUserProcesses=yes`, logind kills all user processes at logout, including the daemon. Run `loginctl enable-linger` to keep sessions across logouts.

```
<runtime>/daemon.sock          # daemon client socket
<runtime>/daemon.lock          # flock: one daemon per user
<runtime>/sessions/<id>.sock   # holder socket
<runtime>/sessions/<id>.json   # session metadata (name, created_at, command, cwd)
```

Key crates: `tokio`, `portable-pty`, `vt100`, `serde`, `postcard`, `tracing`, `nix` (peer credentials, setsid).

#### Session internals

```
SessionManager ── id → SessionHandle ──(messages)──▶ session actor (one tokio task)
                                                    ├─ SessionCore: ring buffer + vt100 model + resume logic (no I/O)
                                                    ├─ PtyBackend:  LocalPty today, holder connection in M4 (§5.6)
                                                    └─ subscribers: one bounded queue per attached client
```

- Only the actor touches a session's state; there is no lock on the output path. Connections talk to it with messages.
- Input never waits: it goes into a per-session queue with a 1 MiB budget of bytes not yet read by the program. Input beyond the budget is rejected with `InputOverflow` (reported once until input is accepted again), so a program that stops reading cannot stall the client connection.
- Process spawn runs on a blocking thread outside the registry lock.

#### Session lifetime

- A session lives until its process exits or it is explicitly killed.
- `KillSession` signals every process group in the session (on Linux found via `/proc/<pid>/stat`, plus the terminal's foreground group): `SIGHUP`, then `SIGTERM` after 3 s, then `SIGKILL` after 2 more seconds. The session stays listed until it has exited; `SessionKilled` is sent then.
- Optional idle timeout (default: none).
- Exited sessions stay in the list until removed or 24 h after exit.

### 4.3 Client Core (`comlink-core`)

Platform-independent Rust library:

- SSH client (`russh`): host key verification, public-key auth, exec channel to `comlink-agent bridge` (§6).
- **One connection per host** (`HostClient`): all sessions, requests and (later) activity events of a host share one SSH connection, one keepalive and one reconnect loop. A phone with four open sessions does one handshake per network change, not four.
- Connection state machine (connecting → attached → disconnected → reconnecting), host-level. On reconnect every attached session is re-attached from its last offset.
- Exponential backoff reconnect with jitter; immediate retry on network-change events from Android.
- Requests issued while offline wait for the connection; requests in flight when it drops fail (they may not be idempotent).
- Each attached session is a `SessionStream` with its own event stream, resume offset (`OffsetTracker`) and offline input buffer (4 KiB).
- Terminal mode per stream: `Emulated` keeps a client-side terminal model (`TerminalState`) for apps that render cells; `Raw` passes bytes through (the CLI, where the local terminal renders).
- `TerminalState::take_damage()` reports the rows changed since the last call, so the UI redraws only those rows and no lock is held across FFI calls.
- Activity subscription for all sessions on a host (§8).

```
HostClient ──┐                     host task
SessionStream┼──(commands)──▶  ├─ connect / reconnect, Ping every 15 s
SessionStream┘                 ├─ requests: id → waiting caller
                               ├─ streams: ch → offset, terminal model, input buffer
                               └─ reader / writer tasks on one connection
```

### 4.4 Android App

- Jetpack Compose UI. The terminal grid is a custom `View` (hosted with `AndroidView`) drawn on a `Canvas` with a monospace font, because Compose has no public API for a custom `InputConnection`.
- Talks to `comlink-core` through `comlink-ffi` (UniFFI, Kotlin bindings): `ComlinkHost` (one connection per host, suspend functions for requests) and `ComlinkSession` (input, resize, scrollback view). The session reports `ScreenChanged` once; the UI then pulls the changed rows with `take_frame()` as runs of equally styled cells, so a burst of output costs one callback and one redraw per frame.
- Custom `InputConnection` for the soft keyboard; extra key row (Esc, Ctrl, Alt, Tab, arrows, `|`, `~`, `/`).
- Hardware keyboard support.
- Screens: host list, session list per host (with activity state), terminal view, settings.
- Host entry fields: hostname, **SSH port (default 22)**, username, key, agent command path (default `comlink-agent`).
- SSH private key generated on the device; stored encrypted with a key held in Android Keystore.
- Foreground service while sessions are being watched (§8.4).
- Clipboard integration (§9).

## 5. Session Persistence and Resume

### 5.1 Output sequencing

Every byte of PTY output gets a monotonically increasing 64-bit offset per session. The holder keeps the last N bytes (default 4 MiB, configurable) in a ring buffer indexed by offset.

### 5.2 Resume algorithm

On attach, the client sends `Attach { session_id, last_offset }`.

The agent responds:

1. **Incremental resume**: if `last_offset` is still in the ring buffer, send bytes `[last_offset, current)`. The client feeds them into its VT model. Lossless and cheap.
2. **Snapshot resume**: if `last_offset` is too old, or the client has no state (fresh app start), send a `Snapshot` built from the server-side terminal model (screen, cursor, modes, up to 2,000 scrollback lines, and the offset it corresponds to). Then stream live output from that offset.

The server-side model is a `vt100` parser without scrollback of its own. Rows that scroll off the main screen are handed to the agent (`on_scroll`) and kept as SGR-formatted text, which is what a snapshot sends. This avoids vt100 allocating a full-width row per scrolled line, and a snapshot only concatenates stored lines. Rows pushed off the alternate screen are not kept (as in xterm). Growing the screen height does not pull scrollback rows back onto the screen.

Because the server keeps its own terminal model, a snapshot is always available, even if the client was gone for days.

### 5.3 Acknowledgement and flow control

- The client sends `Ack { offset }` periodically (every 64 KiB). Reserved for metrics; not used for flow control.
- Each attached client reads live output from a bounded queue (256 chunks). A client too slow to keep up overflows the queue and is marked stale; once its queue has drained, the agent resyncs it with a replay if it is at most 1 MiB behind, otherwise with a snapshot. This keeps `cat hugefile` from overwhelming a slow mobile link. Chunks already queued for a client are merged into one `Output` of up to 64 KiB before sending; nothing waits for more output. Snapshots are built with `block_in_place`, so the daemon's other tasks move to another worker thread meanwhile.
- The PTY is never blocked by slow clients: the shell keeps running at full speed.

### 5.4 Multiple attached clients

Allowed. All attached clients receive output. Terminal size policy: the most recently active client's size wins (configurable: `latest` | `smallest`).

### 5.5 Input during disconnect

Buffered in the client (max 4 KiB). On resume, sent after the agent confirms `Attach`. Overflow is reported to the UI and the overflowing input is dropped.

### 5.6 Surviving agent restarts

#### 5.6.1 Approach

PTY state lives in a **holder** process per session, not in the daemon. The daemon is a stateless router that can be restarted (upgrade, crash, `systemctl restart`) at any time.

```
daemon (restartable)
  ├── connects to holder 1  (<runtime>/sessions/1.sock)
  ├── connects to holder 2
  └── ...
holder (survives daemon restarts)
  owns: PTY master fd, child pid, ring buffer, VT model, activity state
```

Considered alternative: passing PTY master fds to a new daemon over `SCM_RIGHTS` during a graceful restart. Rejected because it does not cover crashes and loses the ring buffer and VT model unless they are serialized as well.

#### 5.6.2 Holder

- Started by the daemon on `CreateSession` with `setsid()` and in its own process group, so that signals to the daemon do not reach it.
- Listens on `<runtime>/sessions/<id>.sock`. Accepts connections only from the same UID (checked with `SO_PEERCRED`).
- Exposes an internal, versioned holder protocol (postcard, length-prefixed): attach/resume, input, resize, kill, activity events. The daemon multiplexes client connections onto it.
- Writes `<id>.json` on start and on metadata change (name, size, last activity).
- Keeps running without a daemon. Output continues into the ring buffer and VT model.
- On child exit: records the exit code, keeps serving resume and snapshot requests until the session is removed or 24 h pass, then deletes its socket and metadata and exits.

#### 5.6.3 Daemon startup and recovery

1. Take `daemon.lock` (exit if another daemon holds it).
2. Scan `<runtime>/sessions/*.json`.
3. Connect to each holder socket; perform the holder handshake (version check).
4. Holders that do not answer: remove their stale socket and metadata (the holder died).
5. Holders that answer with an incompatible holder protocol version: keep them listed as `incompatible`. The user can still kill them. Rule: the holder protocol only changes in backward-compatible ways within a major version, so this should be rare.

Clients connected through the old daemon see their connection drop and reconnect automatically (§6.4). Because holders kept the ring buffer, the resume is incremental.

#### 5.6.4 Interaction with systemd and reboots

- With a systemd user unit, the default `KillMode=control-group` would kill holders when the daemon is stopped. The daemon therefore starts each holder in its own transient scope (`systemd-run --user --scope`) when systemd is available, else it uses `setsid()` only. The shipped unit file sets `KillMode=process` as an extra safeguard. Needs testing on target distributions (open question §16).
- Upgrading the binary on disk does not affect running holders (they keep the old executable inode). New sessions use the new binary.
- An OS reboot ends all processes. Out of scope for v1 (§2.2). Possible later extension: holders periodically save a snapshot and the working directory, and after reboot the session list shows "ended by reboot" with the last screen and a "start a new shell in the same directory" action.

## 6. Transport: SSH

### 6.1 Decision

The app connects with SSH to the user's existing sshd and runs `comlink-agent bridge` over an exec channel. The agent never listens on a network port.

Reasons:

- Authentication, encryption and host verification come from SSH, which users already run and trust. comlink does not ship its own TLS, certificate pinning or pairing protocol.
- No new port to open. The SSH port is configurable per host in the app.
- The exec bridge works even where sshd forbids socket forwarding (`AllowStreamLocalForwarding no`), needs no knowledge of the socket path on the client, and can start the daemon on demand.

Considered: `direct-streamlocal@openssh.com` channels to `daemon.sock`. Avoids one process per connection, but needs the socket path and fails under restrictive sshd configs. May be added as an optimization.

Considered and rejected: TLS/WebSocket with custom pairing (v0.2 design). More code, a new network-facing service, and a second key management system.

Cost: each reconnect needs an SSH handshake (TCP + key exchange + auth: about 3–4 round trips) before the comlink `Attach`. Acceptable because resume is cheap (§5); revisit if measurements on mobile links show otherwise.

### 6.2 Connection sequence

1. TCP connect to `host:port` (port from host settings, default 22).
2. SSH handshake. Host key checked against the app's known-hosts store (§7.1).
3. Public-key authentication with the device key (§7.2).
4. Open a session channel and `exec` `comlink-agent bridge` (command configurable per host, e.g. `~/.cargo/bin/comlink-agent bridge`).
5. The bridge connects to `daemon.sock`, starting the daemon first if needed, then copies bytes in both directions.
6. comlink protocol: `Hello` → `HelloAck` → requests.

### 6.3 Framing

Messages are encoded with `postcard`. On the byte stream each message is prefixed with its length as a `u32` big-endian. Maximum frame size: 16 MiB (larger frames close the connection). The same framing is used on the daemon socket and the holder sockets. A frame is written with one call (prefix and payload in one buffer); writers buffer frames and flush when their outgoing queue is empty, so a burst goes out in few writes.

Protocol version 2. Three kinds of messages:

- **Requests** carry a client-chosen `id` and are answered by exactly one `Response { id, result }`, where `result` is a `Reply` or an `ErrorBody { code, message }`. Responses can arrive out of order (`KillSession` answers when the session has exited), and other messages can be interleaved.
- **Channel messages** belong to one attachment. `Attach` returns a channel handle `ch` (a `u32` scoped to the connection). Hot-path messages carry `ch` instead of the session id string.
- **Connection messages**: `Hello`/`HelloAck`, `Ping`/`Pong`, `Error`.

Client → Agent:

| Message | Fields | Purpose |
|---|---|---|
| `Hello` | `protocol_version`, `client_name`, `features` | Start handshake |
| `Request` | `id`, body (below) | Request with a response |
| `Input` | `ch`, `bytes` | Keystrokes / paste, at most `limits.max_input` bytes |
| `Resize` | `ch`, `cols`, `rows` | Window size change |
| `Ack` | `ch`, `offset` | Output received up to offset |
| `Ping` | `nonce` | Liveness |

Request bodies → successful reply:

| Request | Fields | Reply |
|---|---|---|
| `ListSessions` | — | `SessionList [SessionInfo]` |
| `CreateSession` | `name?`, `cols`, `rows`, `command?`, `env` | `SessionCreated SessionInfo` |
| `Attach` | `session_id`, `last_offset?`, `cols`, `rows` | `Attached { ch, mode: Incremental \| Snapshot }` |
| `Detach` | `ch` | `Detached` |
| `KillSession` | `session_id` | `SessionKilled` (after the session has exited) |
| `WatchActivity` | `enabled` | (M5, feature `activity`) |

Agent → Client:

| Message | Fields | Purpose |
|---|---|---|
| `HelloAck` | `protocol_version`, `agent_version`, `features`, `limits` | Handshake |
| `Response` | `id`, `result` | Answer to a request |
| `Snapshot` | `ch`, `offset`, `cols`, `rows`, `data` | Full state (see below) |
| `Output` | `ch`, `offset`, `bytes` | PTY output starting at offset |
| `Exited` | `ch`, `exit_code` | Process ended; last message of the channel |
| `ChannelError` | `ch`, `ErrorBody` | A channel message failed (e.g. `InputOverflow`, `UnknownChannel`) |
| `ActivityChanged` | `session_id`, `Activity` | Activity state change (§8, feature `activity`) |
| `Notification` | `session_id`, `title?`, `body` | Program-requested notification (§8, feature `activity`) |
| `Clipboard` | `ch`, `data` | Program-requested clipboard write (§9, feature `clipboard`) |
| `Pong` | `nonce` | Liveness |
| `Error` | `ErrorBody` | Connection-level error (handshake, undecodable message) |

Capabilities: `Hello.features` lists optional message families the client understands; `HelloAck.features` is the subset the agent enables. The agent sends messages of a family only when it is enabled, so new families do not break older clients (postcard cannot skip unknown enum variants). `HelloAck.limits` announces `max_frame` (16 MiB), `max_input` (64 KiB per `Input`) and `input_budget` (1 MiB, §4.2). Clients split larger input. A protocol version mismatch is refused with `VersionMismatch`. The agent and client are released together; after upgrading the agent, restart a running daemon.

Snapshot encoding: `data` is a stream of terminal escape sequences that, written to a freshly reset terminal of `cols` x `rows`, reproduces scrollback, screen, cursor and input modes (full reset, scrollback lines, alternate-screen switch if active, then `vt100::Screen::state_formatted()`). The CLI writes it straight to the local terminal; the app feeds it into its VT model. Limitation: while the alternate screen is active, the main screen underneath is not transferred. A `Snapshot` may arrive mid-stream (flow-control resync, §5.3); clients must handle it at any time.

### 6.4 Liveness and reconnect

- SSH keepalive every 15 s; comlink `Ping` every 15 s; connection considered dead after 45 s without any message.
- On Android network change (`ConnectivityManager.NetworkCallback`), the client drops the connection immediately and reconnects instead of waiting for the timeout.
- Reconnect: backoff from 250 ms up to 30 s with jitter; reset after a successful attach.

## 7. Security

### 7.1 Host verification

- The app keeps its own known-hosts store (host, port, key type, SHA-256 fingerprint).
- First connection: the app shows the fingerprint and requires explicit confirmation (TOFU). The user can compare it with `ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub` on the server.
- Changed host key: connection refused, with a warning screen. No "continue anyway" button; the user must delete the old entry explicitly.
- A host with any recorded key that differs from the offered key counts as changed, regardless of key algorithm. This prevents a man-in-the-middle from offering a different key type to turn a known host into a first-connection prompt.
- Known-hosts storage is private (CLI: directory 0700, file 0600).

#### Algorithms

The client uses russh's defaults with these restrictions:

- Host key signatures: Ed25519, ECDSA (P-256/384/521), RSA with SHA-256/512. SHA-1 `ssh-rsa` is not offered (also disabled by default in OpenSSH since 8.8).
- Compression: none.
- Key exchange includes strict KEX (Terrapin mitigation) and a post-quantum hybrid (`mlkem768x25519-sha256`); MACs exclude SHA-1; ciphers are AEAD or CTR only.

### 7.2 Client authentication

- The app generates an Ed25519 key pair per device. The private key is stored encrypted with an AES key held in Android Keystore (Keystore itself does not support Ed25519 on all API levels).
- The app shows the public key in OpenSSH format (copy / share / QR) for the user to add to `~/.ssh/authorized_keys` on the server.
- Optional: importing an existing private key (with passphrase).
- Password authentication is not supported (no password storage).
- Revocation: remove the line from `authorized_keys`. The key comment includes the device name to make this easy.

### 7.3 Agent hardening

- Runs as the invoking user; never requires root.
- No network listener. Only Unix sockets in a `0700` directory; every socket accept checks `SO_PEERCRED` UID equals the agent's UID, and the bridge checks the daemon's UID the same way before relaying.
- Config and metadata files created with mode `0600`.
- Environment: a daemon started by `bridge` receives only an allowlist of the bridge's environment (`HOME`, `USER`, `LOGNAME`, `SHELL`, `PATH`, `LANG`, `LC_*`, `TZ`, `TMPDIR`, `XDG_*` except `XDG_SESSION_*`, `RUST_LOG`) and runs in `$HOME`. Sessions never inherit `SSH_AUTH_SOCK`, `SSH_CONNECTION`, `SSH_CLIENT`, `SSH_TTY`, `SSH_ORIGINAL_COMMAND` or `DISPLAY`, even from a daemon started by hand. Otherwise every session could use the agent forwarded by whichever SSH connection started the daemon.
- No secrets in logs. Terminal output is never logged.
- OSC 52 clipboard reads (`?` queries) are always refused (§9).

### 7.4 Supply chain

- `cargo deny check` (`deny.toml`: RustSec advisories, yanked crates, license allow-list, crates.io as the only source) runs on every push, pull request and daily in CI.
- Dependabot opens weekly update PRs for crates and GitHub Actions.
- GitHub Actions are pinned to full commit SHAs; checkout does not persist credentials.
- CI builds with `--locked`.
- Advisory exceptions require an ID and a written reason in `deny.toml`.

## 8. Activity Detection and Notifications

### 8.1 States

Each session has an activity state, maintained by its holder:

| State | Meaning |
|---|---|
| `Idle` | At a shell prompt; nothing running. |
| `Working` | A command is running. |
| `WaitingInput` | A command is running and appears to wait for the user. |
| `Done` | A command finished since the user last looked (`exit_code`, `duration`). Becomes `Idle` when a client attaches. |
| `Exited` | The session's process exited. |
| `Unknown` | No signals available (e.g. shell integration not installed). |

`Activity` message fields: `state`, `since` (Unix time), `command?` (from shell integration, truncated to 200 chars), `exit_code?`, `duration_ms?`, `source` (which signal set the state).

### 8.2 Signals

The holder's VT parser extracts these from PTY output (vt100 `Callbacks`: `unhandled_osc`, `audible_bell`). Listed by priority:

1. **Explicit comlink state**, for programs and AI agents that want to report precisely: `OSC 7737 ; state=<working|waiting|done> [; msg=<text>] ST`. The number 7737 is chosen to avoid known OSC codes; to be re-checked before release (open question §16).
2. **Shell integration (OSC 133)**, the de facto standard also used by other terminals:
   - `OSC 133;A` prompt start → `Idle` (or `Done` if a command just ended)
   - `OSC 133;C` command start → `Working`
   - `OSC 133;D;<exit>` command end → `Done` with exit code
   - Optional command text via `OSC 633;E;<cmd>` style extension or the comlink snippet's own `OSC 7737;cmd=<text>`.
3. **Notifications**: `OSC 9 ; <body>` and `OSC 777 ; notify ; <title> ; <body>` → `Notification` event (rate limited: 1 per session per 5 s).
4. **Bell** (`BEL` outside an OSC) → `Notification` with body "Bell" (rate limited as above).
5. **Heuristic for `WaitingInput`** (Linux only): while `Working`, if there has been no output for 3 s and the PTY's foreground process group (`tcgetpgrp`) has a process blocked reading the terminal (`/proc/<pid>/wchan` is `n_tty_read` or `wait_woken`), set `WaitingInput`. Checked every 1 s while `Working`. Accuracy needs verification (open question §16). Disabled where `/proc` is unavailable.

Shell integration: `comlink-agent shell-init <bash|zsh|fish>` prints a snippet that emits OSC 133 (and command text). The user adds `eval "$(comlink-agent shell-init bash)"` to their rc file. Automatic injection is not done in v1 (modifying user shells silently is surprising).

### 8.3 Delivery

- `SessionInfo.activity` in `SessionList`.
- After `WatchActivity { enabled: true }`, the daemon sends `ActivityChanged` and `Notification` for every session, attached or not. This is cheap: a few bytes per state change.
- The daemon aggregates holder events; holders keep the current state, so it survives daemon restarts.

### 8.4 Android behavior

- Session list shows a state badge per session.
- System notification when a session enters `WaitingInput`, enters `Done` after running longer than a threshold (default 10 s), or emits a `Notification`. Tapping opens that session.
- Per-host and per-session notification settings (all / waiting only / off).
- Background delivery in v1: a foreground service keeps one SSH connection per watched host with `WatchActivity` enabled. Shown as a persistent notification ("Watching 2 hosts"). The user can stop it. When the app is killed or the service is stopped, no notifications arrive; the sessions keep running.
- Push delivery while the app is not running is not in v1. Options compatible with the self-hosted goal are listed in §16. Google FCM is excluded because it requires a Google-operated service and a Firebase project.

## 9. Clipboard Integration

### 9.1 Remote → phone (OSC 52)

- Programs (tmux, Neovim, `osc52` scripts) write `OSC 52 ; c ; <base64> ST` to set the clipboard.
- The holder decodes it (vt100 `copy_to_clipboard` callback), limits it to 1 MiB, and emits `Clipboard { session_id, data }` to attached clients only.
- The app writes to Android `ClipboardManager`. Policy setting per host: `allow` | `ask` | `deny` (default `ask`: a snackbar "Session wants to copy N characters" with Allow).
- OSC 52 sequences are removed from the output stream sent to the app's VT model and are not included in snapshots, so they are not replayed on resume.
- The CLI client passes `Clipboard` data to the local terminal as OSC 52, so copy works through `comlink-cli` too.

### 9.2 Phone → remote

- Paste is regular `Input`, wrapped in bracketed-paste markers when the remote program enabled bracketed paste mode.
- Clipboard reads by remote programs (`OSC 52 ; c ; ?`) are always refused: a remote program must not be able to read the phone's clipboard.

### 9.3 Out of scope (v1)

- Images and rich text.
- Syncing a remote system clipboard (X11/Wayland) without OSC 52.

## 10. Scripting Interface

Scripts and AI agents can drive sessions through `comlink-cli`, without screen scraping a terminal window. Comparable to `tmux send-keys` / `capture-pane`, with exit codes and activity states.

### 10.1 Targets

- On the server itself: the CLI connects directly to `daemon.sock` (no SSH). This is the main use case: an AI agent or a script on the dev box starting and observing jobs that the user can then watch from the phone.
- From another machine: the same commands with `--ssh user@host[:port]`.

### 10.2 Sessions are addressed by ID or label

`CreateSession` takes an optional `label`. Labels are unique among sessions that have not been removed; creating a session with a label in use fails with `LabelInUse`. Every command below accepts an ID or a label.

### 10.3 Commands

| Command | Behavior | Exit status |
|---|---|---|
| `comlink run [--label L] [--wait] -- CMD ARGS...` | Create a session running `CMD` (not a shell). Prints the session ID. With `--wait`, behaves like `run` + `wait`. | 0 on creation, or the command's exit code with `--wait` |
| `comlink wait TARGET [--timeout SECS] [--until exit\|done\|waiting]` | Block until the session exits (default), a command finishes (`done`, needs shell integration), or the session waits for input. | Session/command exit code; 124 on timeout |
| `comlink capture TARGET [-b] [--lines N] [--ansi]` | Print the visible screen; `-b` adds scrollback; `--ansi` keeps colors as escape sequences. | 0 |
| `comlink send TARGET [--enter] [TEXT...]` | Send `TEXT` (or stdin if no text) as input; `--enter` appends `\r`. `--key NAME` sends named keys (`Enter`, `C-c`, `Up`, `Esc`, ...). | 0 |
| `comlink events [TARGET] [--json]` | Stream activity changes, notifications and exits as they happen (JSON lines with `--json`). | Runs until interrupted |
| `comlink list --json` | Machine-readable session list including activity. | 0 |

Example:

```sh
comlink run --label tests -- make test
comlink wait tests; echo $?
comlink capture -b tests | grep -- '--- FAIL'
```

### 10.4 Protocol additions

| Addition | Kind | Purpose |
|---|---|---|
| `CreateSession.label` | request field | Optional label |
| `Capture { target, scrollback, max_lines, ansi }` → `Captured { session_id, text }` | request / reply | Screen text |
| `Resolve { target }` → `Resolved { session_id }` | request / reply | Label → ID lookup |

`wait` and `events` are built on `WatchActivity` (§8.3), which also reports exits of sessions that are not attached. `send` uses `Input`.

### 10.5 Not adopted

- An embedded scripting language (e.g. Lua). Shell scripts calling the CLI are enough for v1.

## 11. Configuration

`~/.config/comlink/agent.toml` (all optional):

```toml
shell = "/bin/bash"            # default: $SHELL
scrollback_bytes = 4194304     # ring buffer per session
snapshot_scrollback_lines = 2000
max_sessions = 32
idle_timeout = "0"             # 0 = never
resize_policy = "latest"       # latest | smallest
runtime_dir = ""               # default: ~/.local/state/comlink/run

[activity]
waiting_heuristic = true       # §8.2 item 5
waiting_quiet_secs = 3
notification_rate_limit_secs = 5

[clipboard]
max_bytes = 1048576
```

App-side per-host settings: hostname, SSH port, username, key, agent command, clipboard policy, notification policy.

## 12. Error Handling and Edge Cases

| Case | Behavior |
|---|---|
| App killed | Sessions continue; next launch attaches with snapshot resume. |
| Network switch (Wi-Fi ↔ LTE) | Client reconnects immediately (new SSH connection); incremental resume. |
| Client offline for a long time | Ring buffer overflowed → snapshot resume. |
| Huge output burst | Slow client is resynced with a snapshot instead of a full replay. |
| Process exits | `SessionExited` sent; session kept in list until removed or 24 h pass. |
| Daemon restarts / crashes | Holders keep sessions; clients reconnect; incremental resume. |
| Holder crashes | That session is lost; the daemon removes it on its next scan. |
| OS reboot | All sessions lost (v1). |
| `comlink-agent` not installed / not in `PATH` on the server | Exec fails; the app shows the error and the agent-command setting. |
| SSH host key changed | Connection refused with a warning (§7.1). |
| Key not in `authorized_keys` | Auth fails; the app shows the public key to install. |
| Protocol version mismatch | `Error { code: VersionMismatch }`; app shows upgrade notice. |
| Two clients, different sizes | `resize_policy` decides; the other client renders with clipping/padding. |

## 13. Testing Strategy

1. Unit tests for `comlink-proto` codec (round-trip; fuzzing with `cargo-fuzz`).
2. Unit tests for the ring buffer, resume decision logic, OSC parsing (133, 9, 777, 52, 7737) and the activity state machine.
3. Integration tests: daemon and holders in-process or as child processes, a headless `comlink-core` client over the Unix socket; run commands, drop the connection, resume, compare screens.
4. Restart test: kill the daemon with SIGKILL while a client is attached and output is streaming; start a new daemon; assert that the session is listed and the client resumes incrementally with no lost bytes.
5. SSH test: run an `sshd` in a container in CI, connect with `comlink-core`'s SSH client, exercise the bridge, host-key change refusal and auth failure.
6. Network fault injection (latency, drops) using a proxy in tests.
7. `comlink-cli` for manual testing without Android.
8. Android: instrumentation tests for input handling; manual tests on real devices for IME behavior and background notification delivery.

## 14. Future Work

- `direct-streamlocal` channels instead of the exec bridge (§6.1).
- Self-hosted push delivery while the app is not running (§16).
- Restore screen and working directory after an OS reboot (§5.6.4).
- QUIC or mosh-style UDP transport with connection migration.
- Local-echo prediction for high-latency links.
- Session sharing (read-only viewers).
- File upload/download via the existing channel.
- iOS / desktop clients reusing `comlink-core`.

## 15. Milestones

| # | Deliverable | Done when |
|---|---|---|
| M1 | `comlink-proto` + agent with PTY sessions, ring buffer, snapshots | Done (over loopback WebSocket; replaced in M3) |
| M2 | `comlink-core` + `comlink-cli` with resume (incremental + snapshot) | Done |
| M3 | Unix-socket daemon, length-prefixed framing, `bridge` subcommand, SSH client in `comlink-core` (`russh`, known hosts, key auth, configurable port); CLI `--ssh user@host:port`. WebSocket/TCP listener removed. | `comlink-cli --ssh` resumes a session through a real sshd; host key change is refused |
| M4 | Holder processes; daemon recovery scan; systemd unit | SIGKILL of the daemon during output → session survives, client resumes incrementally |
| M5 | Activity detection (OSC 133/7737/9/777, bell, heuristic), `WatchActivity`, OSC 52 `Clipboard`, `shell-init` | `comlink-cli list` shows states; `comlink-cli watch` prints notifications; OSC 52 reaches the local terminal |
| M6 | Android app: host list (with port), known hosts, key generation, terminal view, IME, extra keys, clipboard | Usable shell on a phone through SSH |
| M7 | Android foreground service, activity notifications, network-change reconnect, polish | Wi-Fi↔LTE switch keeps the session usable; a waiting command raises a notification with the app in background |
| M8 | Scripting interface (§10): labels, `run`, `wait`, `capture`, `send`, `events`, `--json` | The example in §10.3 works locally and over `--ssh`. Independent of M6/M7; can be scheduled earlier. |

## 16. Open Questions

1. Minimum Android version (proposal: API 26 / Android 8.0).
2. `russh` maturity on Android (key exchange algorithms supported by common sshd configurations, behavior under network loss). Needs a spike at the start of M3.
3. Holder survival under systemd on target distributions (`systemd-run --user --scope` availability, `KillMode`). Needs testing in M4.
4. Accuracy of the `WaitingInput` heuristic (`wchan` values differ between kernels and for programs that read stdin via `poll`/`epoll`). Needs measurement in M5; may stay opt-in.
5. OSC number for explicit comlink state (7737): confirm it does not collide with codes used by other terminals.
6. Push delivery while the app is not running, compatible with self-hosting: UnifiedPush with a self-hosted ntfy server, or nothing (foreground service only). Decide after M7.
7. ~~VT crate choice~~: `vt100` chosen in M1.

## 17. Implementation Status

| Milestone | Status | Notes |
|---|---|---|
| M1 | Done | |
| M2 | Done | `comlink-cli` attaches with auto-reconnect; detach with `Ctrl-]`. |
| M3 | Done | SSH via `russh` (ring backend, chosen over aws-lc-rs for simpler Android cross-compilation). Daemon on a Unix socket with `SO_PEERCRED` check; `bridge` auto-starts it. WebSocket/TCP removed. |
| Refactor | Done | Agent sessions as actors over a PTY backend (§4.2); protocol v2 (§6.3); host-level multiplexed client (§4.3). |
| M4, M5 | Not started | |
| M6 | In progress | `comlink-ffi` (UniFFI) and the app in `android/`: hosts, device key in Android Keystore, known-hosts prompt, sessions, terminal view with IME, extra keys and paste. No OSC 52 (needs M5); no foreground service (M7). Not yet tested on a device. |
| M7, M8 | Not started | |

Deviations from the sections above:

- Single daemon process: no holders yet, so sessions do not survive daemon restarts (M4).
- Configuration via command-line flags; `agent.toml` is not read yet. A daemon auto-started by `bridge` uses default settings.
- The CLI's local mode runs `comlink-agent bridge` as a subprocess (an extra `Endpoint::Command` transport not described in §6); it is also what the bridge tests use.
- Passphrase-protected key files are not prompted for in the CLI; use ssh-agent.
- Host certificates (`@cert-authority`) are not supported; plain host keys only.
- Session IDs are sequential integers; they are not secrets.
