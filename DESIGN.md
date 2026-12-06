# comlink — Design Document

Status: Draft v0.4 (M1–M4 implemented, see §17)
Date: 2026-12-04

Changes from v0.3:

- A session holds windows, and a window holds panes; each pane is one PTY (§4.2, §6.3). Protocol version 3.
- Sessions survive agent restarts by saving and restoring state instead of keeping processes alive in holder processes (§5.6). This also covers OS reboots; running programs are restarted, not kept.
- New: resume protocol, so a program restarts itself the way it wants after a restore (§5.7).

Changes from v0.2:

- Transport is SSH instead of TLS/WebSocket with custom pairing (§6, §7).
- New: activity detection and notifications (§8).
- New: sessions survive agent restarts via per-session holder processes (replaced in v0.4).
- New: clipboard integration via OSC 52 (§9).
- New: explicit no-telemetry, self-hosted policy (§2.1).
- New: scripting interface for scripts and AI agents (§10).

## 1. Overview

comlink is a remote terminal system for Android.

- **Agent (server)**: runs on a remote host. It owns shell processes (PTYs) and keeps them alive independently of any client and across restarts of the agent itself.
- **App (frontend)**: an Android application that renders the terminal, sends input, and notifies the user when a session needs attention.

Core properties:

1. **Sessions survive client disconnects.** Killing the app, losing the network, or switching from Wi-Fi to LTE does not kill the shell. Reconnecting resumes the same session with the screen restored.
2. **Sessions come back after agent restarts and reboots.** Windows, panes, screens, scrollback and working directories are saved and restored; programs are started again (§5.6).
3. **The phone tells you when a session needs you.** A finished command or a program waiting for input raises a notification.

A session groups related work (one project, say). It holds windows (tabs), and each window holds panes laid out in splits. Each pane is one PTY running one program.

```
+------------------+                     +-------------------------------------------+
|  Android app     |   SSH (port N)      |  Remote host                              |
|                  | ------------------> |  sshd                                     |
|  Kotlin UI       |   exec channel:     |   └─ comlink-agent bridge   (per conn.)   |
|  (Compose)       |   comlink-agent     |        │ Unix socket                      |
|      │ JNI       |   bridge            |        ▼                                  |
|  Rust core       |                     |  comlink-agent daemon  (registry, proto)  |
|  (SSH, protocol, |   length-prefixed   |        ├─ session → window → pane (PTY+VT)│
|   VT, activity)  |   postcard frames   |        └─ <runtime>/state/  (saved state) │
+------------------+                     +-------------------------------------------+
```

## 2. Goals and Non-Goals

### 2.1 Goals

1. Persistent shell sessions on the server, detached from the client lifecycle. Sessions are restored after the agent daemon or the host restarts.
2. Fast, lossless resume after disconnect (scrollback + current screen restored).
3. Tolerate mobile network conditions: high latency, packet loss, IP changes.
4. Multiple sessions per agent; multiple devices per user.
5. Secure by default by reusing SSH: no new network-facing service. Secrets kept by the app (keys, passwords) are encrypted under Android Keystore.
6. Activity detection: know which sessions are working, waiting for the user, or done.
7. Rust for the agent and for shared client logic.
8. **No telemetry.** No analytics, crash reporting, usage tracking or "phone home" of any kind, in the agent or the app. Nothing is sent anywhere except to the user's own server.
9. **Self-hosted.** No accounts and no required third-party service. Everything runs on hardware the user controls: their server (agent) and their phone (app). Distribution: source, release binaries, and an APK installable without Google Play (F-Droid compatible build).

### 2.2 Non-Goals (v1)

- Replacing SSH for general use (no port forwarding, no SFTP, no X11).
- iOS or desktop GUI clients (the Rust core keeps this possible later).
- Multi-user agent (one agent runs as one Unix user).
- Local-echo prediction (mosh-style). Considered for a later version (see §14).
- Keeping processes alive across agent restarts or OS reboots. They are started again from saved state instead (§5.6).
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
│   ├── comlink-agent/      # one binary: daemon, bridge, resume-exec subcommands
│   ├── comlink-core/       # client core: SSH, connection, resume, VT, activity
│   ├── comlink-cli/        # desktop client for testing
│   └── comlink-ffi/        # UniFFI bindings for comlink-core
├── android/                # Gradle project (Kotlin, Compose) (planned)
└── DESIGN.md
```

### 4.2 Agent (`comlink-agent`)

One binary with several roles. Runs as a normal user; never requires root.

| Subcommand | Lifetime | Role |
|---|---|---|
| `comlink-agent daemon` | Long-running, one per user | Owns the PTYs, client protocol, session registry, activity aggregation. Saves its state and restores it on the next start (§5.6). |
| `comlink-agent bridge` | One per client connection | Started by sshd through the SSH exec channel. Connects stdin/stdout to the daemon's Unix socket. Starts the daemon if it is not running. |
| `comlink-agent resume-exec` | Replaced by the program it starts | Registers a resume command for itself, then runs the program (§5.7). |

Runtime directory: `~/.local/state/comlink/run/` (`/tmp/comlink-<uid>/` if that socket path would exceed the Unix socket limit). Mode `0700`, owned by the user; checked before use through a descriptor opened with `O_NOFOLLOW`, and every ancestor must be owned by root or the user and not writable by others unless sticky. The lock file, the log and the socket are created relative to that descriptor.

- Not `$XDG_RUNTIME_DIR`: logind deletes it when the user's last login session ends, and it is unset in some contexts (`UsePAM no`, cron, `su`). A daemon and a bridge that disagree on the directory, or a directory that vanishes, lead to a second daemon and unreachable sessions.
- The daemon checks every 10 s that its socket and lock file are still the files it created (device and inode). If they were removed, it re-creates them. If another daemon has taken the directory over, it logs an error and keeps running, so its sessions are not killed.
- On systemd hosts with `KillUserProcesses=yes`, logind kills all user processes at logout, including the daemon. Run `loginctl enable-linger` to keep sessions across logouts.

```
<runtime>/daemon.sock          # daemon client socket
<runtime>/daemon.lock          # flock: one daemon per user
<runtime>/state/layout         # saved sessions, windows, layout, id counters (§5.6)
<runtime>/state/panes/<id>     # saved screen, cwd, resume command of one pane
```

Key crates: `tokio`, `portable-pty`, `vt100`, `serde`, `postcard`, `tracing`, `nix` (peer credentials, setsid).

#### Sessions, windows and panes

```
SessionManager ─┬─ sessions: id → Session { name, windows: [Window { name, layout, active pane }], active window }
                ├─ panes:    id → PaneHandle ──(messages)──▶ pane actor (one tokio task)
                │                                           ├─ PaneCore:   ring buffer + vt100 model + resume logic (no I/O)
                │                                           ├─ PtyBackend: LocalPty
                │                                           └─ subscribers: one bounded queue per attached client
                └─ saver task: writes <runtime>/state every 10 s (§5.6)
```

- A window's layout is a tree of splits (`right` or `down`, children of equal size) with panes as leaves. The agent keeps it for clients that draw splits; each pane has its own PTY size, set by the clients attached to it (§5.4). A phone shows one pane at a time (§4.4).
- Window and pane IDs are unique within the daemon and never reused, also across restarts (the counters are saved). A client addresses a pane by its ID alone.
- Only the actor touches a pane's state; there is no lock on the output path. Connections talk to it with messages. The registry lock is held only for map updates, never across a spawn or a call into a pane.
- Input never waits: it goes into a per-pane queue with a 1 MiB budget of bytes not yet read by the program. Input beyond the budget is rejected with `InputOverflow` (reported once until input is accepted again), so a program that stops reading cannot stall the client connection.
- Process spawn runs on a blocking thread outside the registry lock. A new window starts in the working directory of the session's active pane, a split in that of the pane being split (Linux; elsewhere in `$HOME`).

#### Lifetime

- A pane lives until its process exits or it is killed. An exited pane stays, showing its last screen and exit code, until it is killed.
- `KillPane` and `KillSession` signal every process group of the pane(s) (on Linux found via `/proc/<pid>/stat`, plus the terminal's foreground group): `SIGHUP`, then `SIGTERM` after 3 s, then `SIGKILL` after 2 more seconds. The reply is sent once the processes have exited. Killing the last pane of a window removes the window; removing the last window removes the session.
- A session counts as exited when all its panes have exited. Exited sessions stay in the list until removed or 24 h after the last pane exited.
- Optional idle timeout (default: none).
- Limit: 64 panes per daemon (`--max-panes`), counted over all sessions. Each pane is a PTY and three threads.

### 4.3 Client Core (`comlink-core`)

Platform-independent Rust library:

- SSH client (`russh`): host key verification, public-key auth, exec channel to `comlink-agent bridge` (§6).
- **One connection per host** (`HostClient`): all sessions, requests and (later) activity events of a host share one SSH connection, one keepalive and one reconnect loop. A phone with four open sessions does one handshake per network change, not four.
- Connection state machine (connecting → attached → disconnected → reconnecting), host-level. On reconnect every attached pane is re-attached from its last offset.
- Exponential backoff reconnect with jitter; immediate retry on network-change events from Android.
- Requests issued while offline wait for the connection; requests in flight when it drops fail (they may not be idempotent).
- Each attached pane is a `SessionStream` with its own event stream, resume offset (`OffsetTracker`) and offline input buffer (4 KiB). Attaching names a session and optionally a pane (default: the session's active pane); the stream remembers which pane it got and re-attaches that pane after a reconnect.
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
- Talks to `comlink-core` through `comlink-ffi` (UniFFI, Kotlin bindings): `ComlinkHost` (one connection per host, suspend functions for requests) and `ComlinkSession` (one attached pane: input, resize, scrollback view). The session reports `ScreenChanged` once; the UI then pulls the changed rows with `take_frame()` as runs of equally styled cells, so a burst of output costs one callback and one redraw per frame.
- Panes: the terminal screen shows one pane at a time, full size. The app bar shows the host name, the session name, then a tab for each pane of the session, also when there is only one. A tab is labeled with the program running in the pane's foreground (`PaneCommands`, polled every 2 s), or with the window and pane number when the agent does not tell. Tapping a tab's name switches to that pane (and makes it the session's active pane, so another device opens the same one); tapping its close icon kills the pane. The menu creates a window, splits the current pane right or down, and closes the current pane. Splits are not drawn side by side on a phone; a tablet layout may do that later.
- Custom `InputConnection` for the soft keyboard; extra key row (A/あ, Esc, Ctrl, Alt, Tab, arrows, `|`, `~`, `/`). Input is direct by default (the field is password-like, so keyboards send each key at once); the A/あ toggle switches to IME input for Japanese, with the text being composed drawn at the cursor until committed.
- Ctrl+Enter and Shift+Enter are sent as `CSI 13 ; <mod> u` (kitty keyboard protocol). The agent answers the protocol's query (`CSI ? u`, with the flags the program pushed) and primary device attributes on the program's input, so programs such as Claude Code turn the protocol on. Other keys keep their legacy encoding.
- Double tap sends Right arrow, which accepts a shell's suggestion (fish).
- Long press on a character selects its word (the run of non-blank cells, so paths and URLs stay whole); moving the finger before lifting it extends the selection, and two handles adjust its ends afterwards, as in an Android text field. A floating menu offers Copy and Select all; the copied clip is marked sensitive. A tap, typing or scrolling ends the selection. Long press where there is no character opens a Paste menu.
- Hardware keyboard support.
- Screens: host list, session list per host (with window and pane counts, activity state), terminal view with pane bar, settings.
- Host entry fields: hostname, **SSH port (default 22)**, username, key, agent command path (default `comlink-agent`).
- SSH private key generated on the device; stored encrypted with a key held in Android Keystore.
- Foreground service while sessions are being watched (§8.4).
- Clipboard integration (§9).
- Terminal settings, shared by all hosts: font (system monospace, or the bundled JetBrains Mono, Fira Code, Source Code Pro; ligatures off so every cell stays one glyph), font size (8–32 sp; pinch zoom saves it too) and color theme (Classic xterm, Tokyo Night, Solarized Dark/Light, Kanagawa Wave, Gruvbox Dark). A theme sets the default colors, the cursor and the 16 ANSI colors; colors 16–255 stay xterm's. A privacy switch (on by default) keeps the terminal screen out of screenshots, screen recordings and the recent apps view (`FLAG_SECURE`); "Copy screen text" marks the clip sensitive so the clipboard preview hides it (Android 13+).

## 5. Session Persistence and Resume

### 5.1 Output sequencing

Every byte of PTY output gets a monotonically increasing 64-bit offset per pane. The agent keeps the last N bytes per pane (default 4 MiB, configurable) in a ring buffer indexed by offset.

The offset of a pane's first byte is the time the PTY was started, in nanoseconds since the Unix epoch, not 0. Offsets of an earlier PTY under the same pane ID (before a restart, §5.6) are therefore always smaller than the new PTY's first offset, as long as the earlier PTY produced less than 1 GB/s on average. A client that resumes with such an offset gets a snapshot instead of bytes of a different stream.

### 5.2 Resume algorithm

On attach, the client sends `Attach { session_id, pane_id, last_offset }`.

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

Allowed. All clients attached to a pane receive its output. Terminal size policy per pane: the most recently active client's size wins (configurable: `latest` | `smallest`).

### 5.5 Input during disconnect

Buffered in the client (max 4 KiB). On resume, sent after the agent confirms `Attach`. Overflow is reported to the UI and the overflowing input is dropped.

### 5.6 Saving and restoring state

#### 5.6.1 Approach

The daemon owns the PTYs and saves its state to disk. When it starts, it reads the saved state and recreates every session: windows, layout, panes, screens and scrollback, and starts a program in each pane again. A daemon restart (upgrade, crash, `systemctl restart`) and an OS reboot are handled the same way.

What is not kept: the running processes themselves. A shell that was running `make` comes back as a new shell in the same directory; a program that registered a resume command (§5.7) is started with that command.

Considered and rejected (v0.3): one holder process per session that owns the PTY and survives daemon restarts. It keeps processes alive across a daemon restart, but not across a reboot or a crash of the holder, needs a holder protocol with its own versioning, and needs each holder in its own systemd scope so that stopping the daemon's unit does not kill it. Saving state covers more cases with one process per user.

Considered: passing PTY master fds to a new daemon over `SCM_RIGHTS` during a graceful restart. Rejected for the same reason (no crash or reboot coverage).

#### 5.6.2 What is saved

```
<runtime>/state/            mode 0700
├── layout                  sessions (id, name, created_at), windows (id, name, layout, active pane),
│                           active window, next session/window/pane IDs
└── panes/<pane id>         size, working directory, resume command, exit status and time,
                            snapshot of screen + scrollback (§5.2, at most `snapshot_scrollback_lines`)
```

- Files are postcard-encoded, start with a format version, are created with mode `0600`, and are replaced atomically (write to a temporary file, then rename). They are opened relative to the runtime directory's descriptor, like the socket (§4.2).
- A pane file is written when the pane produced output since its last save, at most every 10 s. `layout` is written when sessions, windows or panes were created, killed, renamed or selected, checked every 10 s. On `SIGTERM` or `SIGINT` the daemon saves everything before it exits. A crash or `SIGKILL` loses at most the last 10 s of output.
- Working directory: on Linux from `/proc/<pid>/cwd` of the pane's main process, or of the process that registered a resume command. Elsewhere it is not known and restored panes start in `$HOME`.
- The saved files hold terminal contents in plain text, which can include secrets shown on screen. They are as private as the user's home directory (0600 files in a 0700 directory) and are not encrypted: the agent has no key it could keep apart from the data. `--no-restore` turns saving and restoring off; files from earlier runs are then left alone. Deleting `<runtime>/state` discards them.
- If `<runtime>` is the `/tmp` fallback (§4.2), the state is lost when `/tmp` is cleared, typically at reboot.

#### 5.6.3 Restore

At startup, after taking `daemon.lock` and before accepting clients:

1. Read `layout`. A missing file means nothing to restore. A file with an unknown format version, or one that cannot be decoded, is logged and renamed to `layout.unreadable` (kept, not overwritten); the daemon starts empty.
2. For each pane, read its file and rebuild the pane: replay the saved snapshot into the terminal model (not into the ring buffer), so the screen and scrollback are as they were.
3. Panes that had exited are restored as exited, with their screen and exit code. No process is started.
4. For the other panes, write a separator line (`-- restored --`, dim) and start the program:
   - the resume command, if one was registered and still valid when the state was saved (§5.7): run with `$SHELL -c`, followed by `exec $SHELL` so the pane drops to a shell when the program ends, in the registering process's working directory;
   - otherwise the user's shell in the saved working directory.
   A pane whose file is missing or unreadable gets a shell in `$HOME` and an empty screen. A pane whose program cannot be started is restored as exited.
5. Restored panes keep their IDs and size. Their offsets start anew (§5.1), so a client that was attached before the restart resumes with a snapshot.

Clients connected to the old daemon see their connection drop and reconnect automatically (§6.4).

#### 5.6.4 Interaction with systemd

- The shipped user unit can use the default `KillMode=control-group`: stopping the unit sends `SIGTERM` to the daemon, which saves its state; the remaining processes of the sessions are then killed with the unit.
- Upgrading the binary on disk does not affect a running daemon. Restart the daemon to use the new binary (sessions are restored).
- With `KillUserProcesses=yes`, logging out ends the daemon; sessions come back at the next connection, but their programs were restarted. `loginctl enable-linger` keeps the programs running.

### 5.7 Resume protocol

A program can tell the agent how to start it again after a restore, for example an AI agent that should continue the same conversation. It writes to its terminal:

```
OSC 7737 ; resume ; <token> ; <pid> ; <command> ST
```

- `token`: the value of `$COMLINK_PANE_TOKEN`, a random 128-bit value (hex) that the agent puts into the environment of each pane's program. Output that merely passes through the terminal, such as `cat` of a file, cannot register a command because it does not know the token.
- `pid`: the process the command belongs to, usually the program's own PID. The registration is used only while that process is alive and belongs to the pane (its session ID is the pane's main process). When the program exits, the registration lapses on its own.
- `command`: a shell command line run on restore (§5.6.3, step 4). It may contain `;`. An empty command removes the registration.
- One registration per pane; a new one replaces the previous one. Commands are limited to 4 KiB.
- `comlink-agent resume-exec [--resume CMD] -- PROG ARGS...` does this for programs that know nothing about comlink: it registers its own PID with `CMD` (default: `PROG ARGS`, shell-quoted) on `/dev/tty`, then executes `PROG` in place (same PID). Example: `comlink-agent resume-exec --resume 'claude --continue' -- claude`.

Security: a registered command runs with the user's privileges when the daemon next starts. Only processes running in the pane know the token, and those already run as the user.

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

Messages are encoded with `postcard`. On the byte stream each message is prefixed with its length as a `u32` big-endian. Maximum frame size: 16 MiB (larger frames close the connection). The same framing is used on the SSH channel and the daemon socket. A frame is written with one call (prefix and payload in one buffer); writers buffer frames and flush when their outgoing queue is empty, so a burst goes out in few writes.

Protocol version 3. Three kinds of messages:

- **Requests** carry a client-chosen `id` and are answered by exactly one `Response { id, result }`, where `result` is a `Reply` or an `ErrorBody { code, message }`. Responses can arrive out of order (`KillSession` answers when the session has exited), and other messages can be interleaved.
- **Channel messages** belong to one attachment of one pane. `Attach` returns a channel handle `ch` (a `u32` scoped to the connection). Hot-path messages carry `ch` instead of the session and pane id strings.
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
| `CreateSession` | `name?`, `cols`, `rows`, `command?`, `env` | `SessionCreated SessionInfo` (one window with one pane) |
| `CreateWindow` | `session_id`, `name?`, `cols`, `rows`, `command?`, `env` | `PaneCreated { session, pane_id }` |
| `SplitPane` | `pane_id`, `direction: Right \| Down`, `cols`, `rows`, `command?`, `env` | `PaneCreated { session, pane_id }` |
| `SelectPane` | `pane_id` | `PaneSelected` (the pane and its window become active) |
| `Attach` | `session_id`, `pane_id?` (default: active pane), `last_offset?`, `cols`, `rows` | `Attached { ch, pane_id, mode: Incremental \| Snapshot }` |
| `Detach` | `ch` | `Detached` |
| `KillPane` | `pane_id` | `PaneKilled` (after the pane has exited; removes it) |
| `KillSession` | `session_id` | `SessionKilled` (after all panes have exited) |
| `RenameSession` | `session_id`, `name` | `SessionRenamed` (session after the change); only with the `rename_session` feature. The name is stored without control characters, trimmed, at most 64 characters; blank removes it |
| `PaneCommands` | `session_id` | `PaneCommands` (`pane_id`, `command?` per pane); only with the `pane_commands` feature. `command` is the program of the terminal's foreground process group (the pane's main process if unknown): last path component of `argv[0]` without a login shell's `-`, at most 32 characters. `None` once the pane has exited and on platforms without `/proc` |
| `WatchActivity` | `enabled` | (M5, feature `activity`) |

`SessionInfo`: `id`, `name?`, `created_at`, `last_active`, `cols`/`rows` and `attached_clients` (of the active pane, and summed over panes), `exited?` (set when all panes exited; exit code of the last pane to exit), `windows`, `panes`, `active_window`.

- `WindowInfo`: `id`, `name?`, `layout`, `active_pane`. `Layout` is `Pane(pane_id)` or `Split { direction, children: [Layout] }` with children of equal size.
- `PaneInfo`: `id`, `window_id`, `cols`, `rows`, `attached_clients`, `last_active`, `exited?`.

Agent → Client:

| Message | Fields | Purpose |
|---|---|---|
| `HelloAck` | `protocol_version`, `agent_version`, `features`, `limits` | Handshake |
| `Response` | `id`, `result` | Answer to a request |
| `Snapshot` | `ch`, `offset`, `cols`, `rows`, `data` | Full state (see below) |
| `Output` | `ch`, `offset`, `bytes` | PTY output starting at offset |
| `Exited` | `ch`, `exit_code` | The pane's process ended; last message of the channel |
| `ChannelError` | `ch`, `ErrorBody` | A channel message failed (e.g. `InputOverflow`, `UnknownChannel`) |
| `ActivityChanged` | `session_id`, `Activity` | Activity state change (§8, feature `activity`) |
| `Notification` | `session_id`, `title?`, `body` | Program-requested notification (§8, feature `activity`) |
| `Clipboard` | `ch`, `data` | Program-requested clipboard write (§9, feature `clipboard`) |
| `Pong` | `nonce` | Liveness |
| `Error` | `ErrorBody` | Connection-level error (handshake, undecodable message) |

Capabilities: `Hello.features` lists optional message families the client understands; `HelloAck.features` is the subset the agent enables. The agent sends messages of a family only when it is enabled, so new families do not break older clients (postcard cannot skip unknown enum variants). The same holds the other way: a client sends a request that needs a feature (`rename_session`, `pane_commands`) only when the agent enabled it, and otherwise reports that the agent must be updated. The agent answers such a request with `InvalidRequest` if the feature was not enabled on the connection. Which request needs which feature is defined once, in `comlink-proto` (`Request::required_feature`, `ALL_FEATURES`). `HelloAck.limits` announces `max_frame` (16 MiB), `max_input` (64 KiB per `Input`) and `input_budget` (1 MiB, §4.2). Clients split larger input. A protocol version mismatch is refused with `VersionMismatch`. The agent and client are released together; after upgrading the agent, restart a running daemon.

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

- The app generates an Ed25519 key pair per device. The private key is stored encrypted with an AES key held in Android Keystore (Keystore itself does not support Ed25519 on all API levels). The AES key can be used only while the device is unlocked (Android 9+). Secrets sealed by versions before this restriction are re-sealed with the new key at app start; the old, unrestricted key is deleted at a later start that finds none left. Only the private key is stored; the public key is derived from it.
- The app shows the public key in OpenSSH format (copy / share / QR) for the user to add to `~/.ssh/authorized_keys` on the server.
- Importing existing private keys: pasted as text (OpenSSH or PEM). A passphrase is used once to decrypt the key; the key is then stored like the device key, encrypted with the Keystore AES key, and the passphrase is not kept. Each host uses the device key, one imported key, or none.
- Password authentication: optional per host, tried after the key. The `password` method first, then `keyboard-interactive` with the password as the answer to hidden prompts (servers that leave passwords to PAM). The password is stored encrypted with the same Keystore AES key, so that reconnects need no input. Unlike a key, a stolen phone's password cannot be revoked per device on the server; prefer keys.
- Revocation: remove the line from `authorized_keys`. The key comment includes the device name to make this easy.

### 7.3 Agent hardening

- Runs as the invoking user; never requires root.
- No network listener. Only Unix sockets in a `0700` directory; every socket accept checks `SO_PEERCRED` UID equals the agent's UID, and the bridge checks the daemon's UID the same way before relaying.
- Config, metadata and saved state files created with mode `0600` (§5.6.2).
- Environment: a daemon started by `bridge` receives only an allowlist of the bridge's environment (`HOME`, `USER`, `LOGNAME`, `SHELL`, `PATH`, `LANG`, `LC_*`, `TZ`, `TMPDIR`, `XDG_*` except `XDG_SESSION_*`, `RUST_LOG`) and runs in `$HOME`. Sessions never inherit `SSH_AUTH_SOCK`, `SSH_CONNECTION`, `SSH_CLIENT`, `SSH_TTY`, `SSH_ORIGINAL_COMMAND` or `DISPLAY`, even from a daemon started by hand. Otherwise every session could use the agent forwarded by whichever SSH connection started the daemon.
- No secrets in logs. Terminal output is never logged; it is written to disk only as saved state (§5.6.2), which `--no-restore` turns off.
- Resume commands (§5.7) are accepted only with the pane's token, so output passing through a terminal cannot schedule a command.
- OSC 52 clipboard reads (`?` queries) are always refused (§9).

### 7.4 Supply chain

- `cargo deny check` (`deny.toml`: RustSec advisories, yanked crates, license allow-list, crates.io as the only source) runs in CI on every push and pull request that changes dependencies or `deny.toml`, and daily.
- Dependabot opens weekly update PRs for crates and GitHub Actions.
- GitHub Actions are pinned to full commit SHAs; checkout does not persist credentials.
- CI builds with `--locked`.
- Advisory exceptions require an ID and a written reason in `deny.toml`.

## 8. Activity Detection and Notifications

### 8.1 States

Each pane has an activity state, maintained by its actor. A session's state is that of its most urgent pane (`WaitingInput` > `Done` > `Working` > `Idle`):

| State | Meaning |
|---|---|
| `Idle` | At a shell prompt; nothing running. |
| `Working` | A command is running. |
| `WaitingInput` | A command is running and appears to wait for the user. |
| `Done` | A command finished since the user last looked (`exit_code`, `duration`). Becomes `Idle` when a client attaches. |
| `Exited` | The pane's process exited. |
| `Unknown` | No signals available (e.g. shell integration not installed). |

`Activity` message fields: `state`, `since` (Unix time), `command?` (from shell integration, truncated to 200 chars), `exit_code?`, `duration_ms?`, `source` (which signal set the state).

### 8.2 Signals

The pane's VT parser extracts these from PTY output (vt100 `Callbacks`: `unhandled_osc`, `audible_bell`). Listed by priority:

1. **Explicit comlink state**, for programs and AI agents that want to report precisely: `OSC 7737 ; state=<working|waiting|done> [; msg=<text>] ST`. The number 7737 is chosen to avoid known OSC codes; to be re-checked before release (open question §16). The same number carries resume registrations (`OSC 7737 ; resume ; ...`, §5.7).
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
- After `WatchActivity { enabled: true }`, the daemon sends `ActivityChanged` and `Notification` for every pane, attached or not, with its session ID. This is cheap: a few bytes per state change.
- Activity state is not saved (§5.6): restored panes start as `Unknown` or `Idle`.

### 8.4 Android behavior

- Session list shows a state badge per session.
- System notification when a session enters `WaitingInput`, enters `Done` after running longer than a threshold (default 10 s), or emits a `Notification`. Tapping opens that session.
- Per-host and per-session notification settings (all / waiting only / off).
- Background delivery in v1: a foreground service keeps one SSH connection per watched host with `WatchActivity` enabled. Shown as a persistent notification ("Watching 2 hosts"). The user can stop it. When the app is killed or the service is stopped, no notifications arrive; the sessions keep running.
- Push delivery while the app is not running is not in v1. Options compatible with the self-hosted goal are listed in §16. Google FCM is excluded because it requires a Google-operated service and a Firebase project.

## 9. Clipboard Integration

### 9.1 Remote → phone (OSC 52)

- Programs (tmux, Neovim, `osc52` scripts) write `OSC 52 ; c ; <base64> ST` to set the clipboard.
- The pane's VT parser decodes it (vt100 `copy_to_clipboard` callback), limits it to 1 MiB, and emits `Clipboard { session_id, data }` to attached clients only.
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

`CreateSession` takes an optional `label`. Labels are unique among sessions that have not been removed; creating a session with a label in use fails with `LabelInUse`. Every command below accepts an ID or a label. A target names a session's active pane; `TARGET:PANE` names a pane of the session.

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

`wait` and `events` are built on `WatchActivity` (§8.3), which also reports exits of panes that are not attached. `send` uses `Input`.

### 10.5 Not adopted

- An embedded scripting language (e.g. Lua). Shell scripts calling the CLI are enough for v1.

## 11. Configuration

`~/.config/comlink/agent.toml` (all optional):

```toml
shell = "/bin/bash"            # default: $SHELL
scrollback_bytes = 4194304     # ring buffer per pane
snapshot_scrollback_lines = 2000  # also what is saved per pane (§5.6.2)
max_panes = 64
restore = true                 # save state and restore it on start (§5.6)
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
| Pane's process exits | `Exited` sent on its channels; the pane stays until killed. The session is kept in the list until removed or 24 h after its last pane exited. |
| Daemon stopped (`SIGTERM`) | State saved; processes end. The next start restores sessions and restarts programs; clients reconnect and resume with a snapshot. |
| Daemon crashes / `SIGKILL` | As above, from the last periodic save (at most 10 s of output lost). |
| OS reboot | As a daemon stop; sessions are restored when the daemon is started again (first client connection, or the systemd unit). |
| Saved state unreadable or of an unknown format | Logged; the layout file is renamed to `layout.unreadable` and the daemon starts empty. |
| `comlink-agent` not installed / not in `PATH` on the server | Exec fails; the app shows the error and the agent-command setting. |
| SSH host key changed | Connection refused with a warning (§7.1). |
| Key not in `authorized_keys` | Auth fails; the app shows the public key to install. |
| Protocol version mismatch | `Error { code: VersionMismatch }`; app shows upgrade notice. |
| Two clients, different sizes | `resize_policy` decides; the other client renders with clipping/padding. |

## 13. Testing Strategy

1. Unit tests for `comlink-proto` codec (round-trip; fuzzing with `cargo-fuzz`).
2. Unit tests for the ring buffer, resume decision logic, OSC parsing (133, 9, 777, 52, 7737) and the activity state machine.
3. Integration tests: the daemon in-process or as a child process, a headless `comlink-core` client over the Unix socket; run commands, drop the connection, resume, compare screens. Windows and splits: create, attach to each pane, kill a pane and the last pane of a window.
4. Restart test: stop the daemon while a client is attached; start a new daemon; assert that windows, panes, screen text and working directory are back, that a registered resume command ran, that an exited pane is still exited, and that the client reconnects with a snapshot.
5. SSH test: run an `sshd` in a container in CI, connect with `comlink-core`'s SSH client, exercise the bridge, host-key change refusal and auth failure.
6. Network fault injection (latency, drops) using a proxy in tests.
7. `comlink-cli` for manual testing without Android.
8. Android: instrumentation tests for input handling; manual tests on real devices for IME behavior and background notification delivery.

## 14. Future Work

- `direct-streamlocal` channels instead of the exec bridge (§6.1).
- Self-hosted push delivery while the app is not running (§16).
- Draw splits side by side in the CLI and on tablets (§4.4).
- Working directory of panes on macOS and BSD (§5.6.2).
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
| M4 | Windows and panes (protocol v3); state save and restore; resume protocol and `resume-exec`; CLI and app support for panes | Stopping and starting the daemon brings back windows, panes, screens and working directories; a registered resume command runs |
| M5 | Activity detection (OSC 133/7737/9/777, bell, heuristic), `WatchActivity`, OSC 52 `Clipboard`, `shell-init` | `comlink-cli list` shows states; `comlink-cli watch` prints notifications; OSC 52 reaches the local terminal |
| M6 | Android app: host list (with port), known hosts, key generation, terminal view, IME, extra keys, clipboard | Usable shell on a phone through SSH |
| M7 | Android foreground service, activity notifications, network-change reconnect, polish | Wi-Fi↔LTE switch keeps the session usable; a waiting command raises a notification with the app in background |
| M8 | Scripting interface (§10): labels, `run`, `wait`, `capture`, `send`, `events`, `--json` | The example in §10.3 works locally and over `--ssh`. Independent of M6/M7; can be scheduled earlier. |

## 16. Open Questions

1. Minimum Android version (proposal: API 26 / Android 8.0).
2. `russh` maturity on Android (key exchange algorithms supported by common sshd configurations, behavior under network loss). Needs a spike at the start of M3.
3. ~~Holder survival under systemd~~: holders replaced by saved state in v0.4 (§5.6.1).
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
| M4 | Done | Windows, splits and panes; saved state in `<runtime>/state`; resume protocol and `resume-exec`. No systemd unit shipped yet. |
| M5 | Not started | |
| M6 | In progress | `comlink-ffi` (UniFFI) and the app in `android/`: hosts, device key in Android Keystore, known-hosts prompt, sessions, terminal view with IME, extra keys, paste and the pane bar. No OSC 52 (needs M5); no foreground service (M7). Not yet tested on a device. |
| M7, M8 | Not started | |

Deviations from the sections above:

- The working directory of panes is known on Linux only (§5.6.2).
- Configuration via command-line flags; `agent.toml` is not read yet. A daemon auto-started by `bridge` uses default settings.
- The CLI's local mode runs `comlink-agent bridge` as a subprocess (an extra `Endpoint::Command` transport not described in §6); it is also what the bridge tests use.
- Passphrase-protected key files are not prompted for in the CLI; use ssh-agent.
- Host certificates (`@cert-authority`) are not supported; plain host keys only.
- Session, window and pane IDs are sequential integers; they are not secrets.
