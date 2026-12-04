# comlink — Design Document

Status: Draft v0.2 (M1/M2 implemented, see §14)
Date: 2026-12-04

## 1. Overview

comlink is a remote terminal system for Android.

- **Agent (server)**: a long-running daemon on a remote host. It owns shell processes (PTYs) and keeps them alive independently of any client.
- **App (frontend)**: an Android application that renders the terminal and sends input.

The core property: **sessions survive client disconnects**. Killing the app, losing the network, or switching from Wi-Fi to LTE does not kill the shell. Reconnecting resumes the same session with the screen restored.

```
+------------------+        TLS (WebSocket)        +-----------------------------+
|  Android app     | <---------------------------> |  comlink-agent (remote host)|
|                  |                                |                             |
|  Kotlin UI       |   frames: input / output /     |  Session manager            |
|  (Compose)       |   resize / resume / snapshot   |   ├─ Session 1: PTY + VT    |
|      │ JNI       |                                |   ├─ Session 2: PTY + VT    |
|  Rust core       |                                |   └─ ...                    |
|  (protocol, VT)  |                                |  Auth / device registry     |
+------------------+                                +-----------------------------+
```

## 2. Goals and Non-Goals

### 2.1 Goals

1. Persistent shell sessions on the server, detached from the client lifecycle.
2. Fast, lossless resume after disconnect (scrollback + current screen restored).
3. Tolerate mobile network conditions: high latency, packet loss, IP changes.
4. Multiple sessions per agent; multiple devices per user.
5. Secure by default: encrypted transport, per-device credentials, no password auth.
6. Rust for the agent and for shared client logic.

### 2.2 Non-Goals (v1)

- Replacing SSH for general use (no port forwarding, no SFTP, no X11).
- iOS or desktop clients (the Rust core keeps this possible later).
- Multi-user agent (one agent runs as one Unix user).
- Local-echo prediction (mosh-style). Considered for a later version (see §11).

## 3. Language Choice

Request: Rust everywhere. Assessment:

| Component | Language | Reason |
|---|---|---|
| Agent | Rust | Good fit: async I/O (tokio), PTY handling, single static binary. |
| Client core (protocol, VT emulation, reconnect logic) | Rust | Shared, testable on desktop, reusable for future clients. |
| Android UI | Kotlin + Jetpack Compose | See below. |

**Proposal: Kotlin for the Android UI layer, Rust for everything else.**

A pure-Rust Android UI is possible but costly:

- IME (soft keyboard) integration, composing text, and accessibility require Android framework APIs (`InputConnection`, `AccessibilityNodeInfo`). From Rust these are reachable only through JNI with large boilerplate.
- Lifecycle (foreground service, notifications, background restrictions) is Java/Kotlin API surface.
- Rust UI toolkits on Android (egui, Slint, etc.) have weak IME support, which is critical for a terminal.

The Rust core is exposed to Kotlin via **UniFFI** (generated bindings, `.so` built with `cargo-ndk`). Kotlin is a thin layer: rendering, input, lifecycle.

## 4. Components

### 4.1 Repository Layout (planned)

```
comlink/
├── Cargo.toml              # workspace
├── crates/
│   ├── comlink-proto/      # wire protocol types + codec (shared)
│   ├── comlink-agent/      # server daemon binary
│   ├── comlink-core/       # client core: connection, resume, VT model
│   └── comlink-ffi/        # UniFFI bindings for comlink-core
├── android/                # Gradle project (Kotlin, Compose)
└── DESIGN.md
```

### 4.2 Agent (`comlink-agent`)

Runs as a normal user (no root). Started via systemd user unit or manually.

Responsibilities:

1. Listen on a TCP port with TLS.
2. Authenticate devices.
3. Manage sessions: create, list, attach, detach, kill.
4. For each session:
   - Spawn the user's shell in a PTY (`portable-pty` or `nix::pty`).
   - Read PTY output continuously, even with no client attached.
   - Feed output into a **server-side terminal model** (`alacritty_terminal` or `vt100` crate) to track the current screen.
   - Append output to a **sequenced ring buffer** for incremental resume.
5. Persist session metadata (not PTY state) so `list` works after a client restart.

Key crates: `tokio`, `tokio-rustls`, `tokio-tungstenite`, `portable-pty`, `alacritty_terminal` (or `vt100`), `serde`, `postcard` (binary encoding), `tracing`.

#### Session lifetime

- A session lives until its shell exits or it is explicitly killed.
- Optional idle timeout (default: none).
- Agent restart kills sessions in v1 (PTYs cannot be handed over trivially). Mitigation: the agent is meant to be long-lived; a future version may split a per-session holder process (see §11).

### 4.3 Client Core (`comlink-core`)

Platform-independent Rust library:

- Connection state machine (connecting → authenticating → attached → disconnected → reconnecting).
- Exponential backoff reconnect with jitter; immediate retry on network-change events from Android.
- Client-side terminal model (same VT crate as the agent) that produces a render grid (cells: char, fg, bg, attrs) for the UI.
- Tracks the last received output sequence number for resume.
- Input queue: keystrokes typed while disconnected are buffered (bounded) and sent after resume.

### 4.4 Android App

- Jetpack Compose UI; terminal grid drawn on a `Canvas` with a monospace font.
- Custom `InputConnection` for the soft keyboard; extra key row (Esc, Ctrl, Alt, Tab, arrows, `|`, `~`, `/`).
- Hardware keyboard support.
- Foreground service while a session is attached, to keep the connection alive in background (user-visible notification). When the app is killed, nothing is lost: the agent keeps the session.
- Screens: host list, session list per host, terminal view, settings.
- Credentials stored in Android Keystore.

## 5. Session Persistence and Resume

This is the central mechanism.

### 5.1 Output sequencing

Every byte of PTY output gets a monotonically increasing 64-bit offset per session. The agent keeps the last N bytes (default 4 MiB, configurable) in a ring buffer indexed by offset.

### 5.2 Resume algorithm

On attach, the client sends `Attach { session_id, last_offset }`.

The agent responds:

1. **Incremental resume** — if `last_offset` is still in the ring buffer: send bytes `(last_offset, current]`. The client feeds them into its VT model. Lossless and cheap.
2. **Snapshot resume** — if `last_offset` is too old, or the client has no state (fresh app start): send a `Snapshot` built from the server-side terminal model:
   - current screen grid, cursor position, modes (alt screen, application cursor keys, bracketed paste, etc.)
   - recent scrollback lines (bounded, default 2,000 lines)
   - the offset the snapshot corresponds to
   
   Then stream live output from that offset.

Because the server keeps its own terminal model, a snapshot is always available, even if the client was gone for days and gigabytes of output went by.

### 5.3 Acknowledgement and flow control

- The client sends `Ack { offset }` periodically (e.g. every 64 KiB or 200 ms). Used for metrics and to bound unacked data in flight.
- Implementation (M1): each attached client reads live output from a bounded broadcast channel (256 chunks). A client too slow to keep up overflows the channel; the agent then resyncs it with a replay if it is at most 1 MiB behind, otherwise with a snapshot. `Ack` is accepted but not yet used.
- Original plan: if unacked data exceeds a window (default 1 MiB), the agent stops sending live bytes and, when the client catches up, may switch to a snapshot instead of replaying everything. This keeps `cat hugefile` from overwhelming a slow mobile link. The PTY itself is never blocked: the shell keeps running at full speed.

### 5.4 Multiple attached clients

Allowed. All attached clients receive output. Terminal size policy: the most recently active client's size wins (configurable: `latest` | `smallest`).

### 5.5 Input during disconnect

Buffered in the client (max 4 KiB). On resume, sent after the replay/snapshot is applied. Discarded with a UI notice if the user switches session.

## 6. Protocol

### 6.1 Transport

**v1: WebSocket over TLS 1.3** (binary frames).

Reasons:
- Works through most firewalls, proxies, and reverse proxies (can sit behind nginx/Caddy on 443).
- Mature crates on both sides.
- Reconnect cost is acceptable because resume is cheap (§5).

**Considered: QUIC (`quinn`)**. Gives connection migration across IP changes and no head-of-line blocking. Deferred to v2 because UDP is often blocked on mobile/corporate networks and the protocol layer (§6.2) is transport-agnostic, so it can be added later as a second transport.

### 6.2 Framing

Messages are encoded with `postcard` (serde, compact binary). Each WebSocket binary frame carries one message. Protocol version is negotiated in `Hello`.

Client → Agent:

| Message | Fields | Purpose |
|---|---|---|
| `Hello` | `protocol_version`, `client_name` | Start handshake |
| `AuthResponse` | `device_id`, `signature` | Answer challenge (M3) |
| `ListSessions` | — | Enumerate sessions |
| `CreateSession` | `name?`, `cols`, `rows`, `command?`, `env?` | New PTY session |
| `Attach` | `session_id`, `last_offset?`, `cols`, `rows` | Attach / resume |
| `Detach` | `session_id` | Detach without killing |
| `Input` | `session_id`, `bytes` | Keystrokes / paste |
| `Resize` | `session_id`, `cols`, `rows` | Window size change |
| `Ack` | `session_id`, `offset` | Output received up to offset |
| `KillSession` | `session_id` | Terminate a session, or remove an exited one |
| `Ping` | `nonce` | Liveness |

Agent → Client:

| Message | Fields | Purpose |
|---|---|---|
| `HelloAck` | `protocol_version`, `agent_version`, `challenge` (M3) | Handshake + auth challenge |
| `AuthResult` | `ok`, `reason?` | Auth outcome (M3) |
| `SessionList` | `[SessionInfo]` | id, name, created_at, last_active, size, attached_clients, exited |
| `SessionCreated` | `SessionInfo` | Reply to `CreateSession` |
| `Attached` | `session_id`, `mode: Incremental \| Snapshot` | Attach result |
| `Detached` | `session_id` | Reply to `Detach` |
| `Snapshot` | `session_id`, `offset`, `cols`, `rows`, `data` | Full state (see below) |
| `Output` | `session_id`, `offset`, `bytes` | PTY output starting at offset |
| `SessionExited` | `session_id`, `exit_code` | Shell ended |
| `SessionKilled` | `session_id` | Reply to `KillSession` |
| `Pong` | `nonce` | Liveness |
| `Error` | `code`, `message` | Error |

Snapshot encoding: `data` is a stream of terminal escape sequences that, written to a freshly reset terminal of `cols` x `rows`, reproduces scrollback, screen, cursor and input modes (full reset, scrollback lines, alternate-screen switch if active, then `vt100::Screen::state_formatted()`). This lets the CLI write a snapshot straight to the local terminal and the app feed it into its own VT model, with no separate cell format. Limitation: while the alternate screen is active, the main screen underneath is not transferred.

A `Snapshot` may also arrive mid-stream (flow-control resync, §5.3); clients must handle it at any time.

### 6.3 Liveness

- `Ping` every 15 s from the client; connection considered dead after 2 missed `Pong`s (45 s).
- On Android network change (`ConnectivityManager.NetworkCallback`), the client drops the socket immediately and reconnects instead of waiting for timeout.

## 7. Security

### 7.1 Transport

- TLS 1.3 only (`rustls`).
- The agent generates a self-signed certificate on first start. The app pins the certificate's SHA-256 fingerprint at pairing time (TOFU with explicit confirmation). Optionally, a CA-issued certificate can be used when the agent is behind a reverse proxy.

### 7.2 Device authentication

Per-device Ed25519 key pairs. No passwords.

Pairing flow:

1. On the server: `comlink-agent pair` prints a one-time pairing code (and a QR code) containing `host:port`, certificate fingerprint, and a short-lived token (valid 5 minutes, single use).
2. The app scans the QR / enters the code, generates an Ed25519 key pair in Android Keystore (or in app storage, encrypted by Keystore if Ed25519 is not supported by the device's Keystore), connects, presents the token and its public key.
3. The agent stores the public key in `~/.config/comlink/devices.toml` with a device name.
4. Subsequent connections: challenge–response signature over `(challenge || session transcript hash)`.

Revocation: `comlink-agent devices list` / `comlink-agent devices revoke <id>`.

### 7.3 Agent hardening

- Runs as the invoking user; never requires root.
- Binds to `127.0.0.1` by default; exposing to the network is an explicit config change (`listen = "0.0.0.0:7443"`). Recommended deployment: behind a VPN (WireGuard / Tailscale) or reverse proxy.
- Rate limiting on failed auth attempts per source IP.
- Config and key files created with mode `0600`; agent refuses to start if they are group/world-readable.
- No secrets in logs.

## 8. Configuration

`~/.config/comlink/agent.toml`:

```toml
listen = "127.0.0.1:7443"
shell = "/bin/bash"            # default: $SHELL
scrollback_bytes = 4194304     # ring buffer per session
snapshot_scrollback_lines = 2000
max_sessions = 32
idle_timeout = "0"             # 0 = never
resize_policy = "latest"       # latest | smallest
```

## 9. Error Handling and Edge Cases

| Case | Behavior |
|---|---|
| App killed | Session continues; next launch attaches with snapshot resume. |
| Network switch (Wi-Fi ↔ LTE) | Client reconnects immediately; incremental resume. |
| Client offline for a long time | Ring buffer overflowed → snapshot resume. |
| Huge output burst | Flow-control window; client receives snapshot instead of full replay. |
| Shell exits | `SessionExited` sent to attached clients; session marked exited, kept in list until acknowledged or 24 h pass. |
| Agent restarts | Sessions lost (v1). Clients see session-not-found and offer to create a new one. |
| Protocol version mismatch | `Error { code: VersionMismatch }`; app shows upgrade notice. |
| Two clients, different sizes | `resize_policy` decides; the other client renders with clipping/padding. |

## 10. Testing Strategy

1. Unit tests for `comlink-proto` codec (round-trip, fuzzing with `cargo-fuzz`).
2. Unit tests for the ring buffer and resume decision logic.
3. Integration tests: spawn agent in-process, connect a headless `comlink-core` client, run commands, drop the connection, resume, assert screen equality between server and client VT models.
4. Network fault injection (latency, drops) using a proxy in tests.
5. A desktop CLI client (`comlink-cli`, built on `comlink-core`) for manual testing without Android.
6. Android: instrumentation tests for input handling; manual tests on real devices for IME behavior.

## 11. Future Work

- QUIC transport with connection migration.
- Local-echo prediction for high-latency links.
- Per-session holder process so sessions survive agent upgrades/restarts.
- Session sharing (read-only viewers).
- File upload/download via the existing channel.
- iOS / desktop clients reusing `comlink-core`.

## 12. Milestones

| # | Deliverable | Done when |
|---|---|---|
| M1 | `comlink-proto` + `comlink-agent` with PTY sessions, ring buffer, WebSocket (plain, loopback only) | Agent runs; sessions listed and created via test client |
| M2 | `comlink-core` + `comlink-cli` with resume (incremental + snapshot) | Kill CLI, reconnect, screen restored |
| M3 | TLS, device pairing and Ed25519 auth; lift the loopback-only restriction | Unpaired client rejected; paired client connects over TLS |
| M4 | Android app: host list, terminal view, IME, extra keys | Usable shell on a phone |
| M5 | Android foreground service, network-change reconnect, polish | Wi-Fi↔LTE switch keeps session usable |

## 13. Open Questions

1. ~~VT crate choice~~: `vt100` chosen in M1. Its `state_formatted()` gives a ready-made snapshot encoding. Revisit `alacritty_terminal` if rendering fidelity on Android is insufficient.
2. Ed25519 support in Android Keystore varies by API level; fallback storage strategy needs confirmation on target min SDK.
3. Minimum Android version (proposal: API 26 / Android 8.0).

## 14. Implementation Status

| Milestone | Status | Notes |
|---|---|---|
| M1 | Done | TLS moved to M3 so that certificate pinning and pairing land together. Until then the agent refuses to bind non-loopback addresses; use an SSH tunnel (`ssh -L 7443:127.0.0.1:7443 host`). |
| M2 | Done | `comlink-cli` attaches with auto-reconnect; detach with `Ctrl-]`. |
| M3–M5 | Not started | |

Deviations from the sections above, all in M1/M2:

- Configuration is via command-line flags; `agent.toml` (§8) is not read yet.
- Exited sessions are kept until `KillSession` or 24 h after exit.
- Session IDs are sequential integers; they are not secrets.
