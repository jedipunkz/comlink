//! A task that keeps one session attached across disconnects.
//!
//! ```text
//! loop {
//!     connect + Hello
//!     Request Attach { last_offset }  // → channel id; incremental or snapshot resume
//!     flush input typed while offline
//!     relay output / input / resize, Ping every PING_INTERVAL
//!     on error: emit Disconnected, back off, retry
//! }
//! ```

use std::sync::{Arc, Mutex};
use std::time::Duration;

use comlink_proto::ResumeMode;
use comlink_proto::{
    ChannelId, ClientMsg, ErrorBody, ErrorCode, Reply, Request, ServerMsg, SessionId,
};
use tokio::sync::mpsc;
use tokio::time::{Instant, MissedTickBehavior, interval, sleep_until};

use crate::{
    Applied, Backoff, ConnReceiver, ConnSender, Connection, Endpoint, Error, PendingInput,
    TerminalState,
};

pub const PING_INTERVAL: Duration = Duration::from_secs(15);
/// Connection is considered dead after this long without any message.
pub const DEAD_AFTER: Duration = Duration::from_secs(45);
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const ACK_EVERY: u64 = 64 * 1024;
/// Request id of the `Attach` on each connection (one request per connection).
const ATTACH_ID: u32 = 1;
const DETACH_ID: u32 = 2;
const PENDING_INPUT_CAP: usize = 4096;

#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub endpoint: Endpoint,
    pub client_name: String,
    pub session_id: SessionId,
    pub cols: u16,
    pub rows: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionEvent {
    Connected {
        mode: ResumeMode,
    },
    Disconnected {
        reason: String,
        retry_in: Duration,
    },
    /// Terminal must be reset, then `data` written.
    Reset(Vec<u8>),
    Output(Vec<u8>),
    /// Input was discarded because the offline buffer is full.
    InputDropped(usize),
    /// The agent discarded input because the program has not read earlier
    /// input yet (e.g. it is busy or stopped). The connection stays up.
    InputRejected,
    /// The session's process exited. The task ends after this.
    Exited {
        exit_code: Option<u32>,
    },
    /// Unrecoverable error (e.g. session not found). The task ends after this.
    Fatal(String),
}

#[derive(Debug)]
enum Command {
    Input(Vec<u8>),
    Resize(u16, u16),
    ReconnectNow,
    Detach,
}

/// Control handle. Dropping it detaches the session (it keeps running on the
/// agent).
#[derive(Clone)]
pub struct SessionHandle {
    cmd: mpsc::UnboundedSender<Command>,
    terminal: Arc<Mutex<TerminalState>>,
}

impl SessionHandle {
    pub fn input(&self, bytes: Vec<u8>) {
        let _ = self.cmd.send(Command::Input(bytes));
    }

    pub fn resize(&self, cols: u16, rows: u16) {
        let _ = self.cmd.send(Command::Resize(cols, rows));
    }

    /// Drop the current connection (if any) and reconnect immediately, e.g.
    /// on a network change.
    pub fn reconnect_now(&self) {
        let _ = self.cmd.send(Command::ReconnectNow);
    }

    pub fn detach(&self) {
        let _ = self.cmd.send(Command::Detach);
    }

    /// Client-side terminal model, for UIs that render cells themselves.
    pub fn terminal(&self) -> Arc<Mutex<TerminalState>> {
        Arc::clone(&self.terminal)
    }
}

/// Start the session task on the current tokio runtime.
pub fn spawn(cfg: SessionConfig) -> (SessionHandle, mpsc::UnboundedReceiver<SessionEvent>) {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    let terminal = Arc::new(Mutex::new(TerminalState::new(cfg.cols, cfg.rows)));
    let driver = Driver {
        cols: cfg.cols,
        rows: cfg.rows,
        cfg,
        cmd: cmd_rx,
        events: ev_tx,
        terminal: Arc::clone(&terminal),
        pending: PendingInput::new(PENDING_INPUT_CAP),
        ch: None,
        max_input: usize::MAX,
    };
    tokio::spawn(driver.run());
    (
        SessionHandle {
            cmd: cmd_tx,
            terminal,
        },
        ev_rx,
    )
}

struct Driver {
    cfg: SessionConfig,
    cols: u16,
    rows: u16,
    cmd: mpsc::UnboundedReceiver<Command>,
    events: mpsc::UnboundedSender<SessionEvent>,
    terminal: Arc<Mutex<TerminalState>>,
    pending: PendingInput,
    /// Channel of the current connection, once the agent confirmed `Attach`.
    ch: Option<ChannelId>,
    /// `Limits::max_input` of the current agent.
    max_input: usize,
}

/// Why an attached connection ended.
enum End {
    Lost(Error),
    Reconnect,
    Detached,
    Exited(Option<u32>),
    Fatal(String),
}

impl Driver {
    fn emit(&self, ev: SessionEvent) -> bool {
        self.events.send(ev).is_ok()
    }

    fn offset(&self) -> Option<u64> {
        self.terminal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .offset()
    }

    async fn run(mut self) {
        let mut backoff = Backoff::default();
        loop {
            let end = match tokio::time::timeout(
                CONNECT_TIMEOUT,
                Connection::connect(&self.cfg.endpoint, &self.cfg.client_name),
            )
            .await
            {
                Ok(Ok(conn)) => {
                    self.max_input = (conn.info().limits.max_input as usize).max(1);
                    let (tx, rx) = conn.split();
                    self.attached(tx, rx, &mut backoff).await
                }
                Ok(Err(e)) if e.is_fatal() => End::Fatal(e.to_string()),
                Ok(Err(e)) => End::Lost(e),
                Err(_) => End::Lost(Error::Timeout),
            };
            let reason = match end {
                End::Detached => return,
                End::Exited(exit_code) => {
                    self.emit(SessionEvent::Exited { exit_code });
                    return;
                }
                End::Fatal(msg) => {
                    self.emit(SessionEvent::Fatal(msg));
                    return;
                }
                End::Reconnect => {
                    backoff.reset();
                    continue;
                }
                End::Lost(e) => e.to_string(),
            };
            let delay = backoff.next_delay();
            if !self.emit(SessionEvent::Disconnected {
                reason,
                retry_in: delay,
            }) {
                return;
            }
            if !self.wait_offline(Instant::now() + delay).await {
                return;
            }
        }
    }

    /// Handle commands while disconnected until `deadline`. Returns `false`
    /// if the task should stop.
    async fn wait_offline(&mut self, deadline: Instant) -> bool {
        loop {
            tokio::select! {
                _ = sleep_until(deadline) => return true,
                cmd = self.cmd.recv() => match cmd {
                    None | Some(Command::Detach) => return false,
                    Some(Command::ReconnectNow) => return true,
                    Some(Command::Resize(c, r)) => self.set_size(c, r),
                    Some(Command::Input(b)) => self.buffer_input(&b),
                },
            }
        }
    }

    fn buffer_input(&mut self, bytes: &[u8]) {
        if !self.pending.push(bytes) {
            self.emit(SessionEvent::InputDropped(bytes.len()));
        }
    }

    fn set_size(&mut self, cols: u16, rows: u16) {
        self.cols = cols;
        self.rows = rows;
        self.terminal
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .resize(cols, rows);
    }

    async fn attached(
        &mut self,
        mut tx: ConnSender,
        mut rx: ConnReceiver,
        backoff: &mut Backoff,
    ) -> End {
        let attach = Request::Attach {
            session_id: self.cfg.session_id.clone(),
            last_offset: self.offset(),
            cols: self.cols,
            rows: self.rows,
        };
        self.ch = None;
        if let Err(e) = tx.request(ATTACH_ID, attach).await {
            return End::Lost(e);
        }

        let mut ping = interval(PING_INTERVAL);
        ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
        ping.tick().await;
        let mut last_rx = Instant::now();
        let mut last_ack = self.offset().unwrap_or(0);
        let mut nonce = 0u64;

        let end = loop {
            tokio::select! {
                msg = rx.recv() => {
                    let msg = match msg {
                        Ok(m) => m,
                        Err(e) => break End::Lost(e),
                    };
                    last_rx = Instant::now();
                    let was_attached = self.ch.is_some();
                    match self.on_server_msg(msg) {
                        Ok(Some(end)) => break end,
                        Ok(None) => {}
                        Err(e) => break End::Lost(e),
                    }
                    let Some(ch) = self.ch else { continue };
                    if !was_attached {
                        // Agent confirmed the attach: flush offline input.
                        backoff.reset();
                        let bytes = self.pending.take();
                        if let Err(e) = self.send_input(&mut tx, ch, bytes).await {
                            break End::Lost(e);
                        }
                    }
                    if let Some(off) = self.offset()
                        && off - last_ack.min(off) >= ACK_EVERY {
                            last_ack = off;
                            if let Err(e) = tx.send(&ClientMsg::Ack { ch, offset: off }).await {
                                break End::Lost(e);
                            }
                        }
                }
                cmd = self.cmd.recv() => {
                    let result = match cmd {
                        None | Some(Command::Detach) => {
                            if let Some(ch) = self.ch {
                                let _ = tx.request(DETACH_ID, Request::Detach { ch }).await;
                            }
                            break End::Detached;
                        }
                        Some(Command::ReconnectNow) => break End::Reconnect,
                        Some(Command::Resize(c, r)) => {
                            self.set_size(c, r);
                            // Before the attach completes, the size goes with
                            // the next Attach instead.
                            match self.ch {
                                Some(ch) => tx.send(&ClientMsg::Resize { ch, cols: c, rows: r }).await,
                                None => Ok(()),
                            }
                        }
                        Some(Command::Input(bytes)) => match self.ch {
                            Some(ch) => self.send_input(&mut tx, ch, bytes).await,
                            None => {
                                self.buffer_input(&bytes);
                                Ok(())
                            }
                        },
                    };
                    if let Err(e) = result {
                        break End::Lost(e);
                    }
                }
                _ = ping.tick() => {
                    if last_rx.elapsed() >= DEAD_AFTER {
                        break End::Lost(Error::Timeout);
                    }
                    nonce = nonce.wrapping_add(1);
                    if let Err(e) = tx.send(&ClientMsg::Ping { nonce }).await {
                        break End::Lost(e);
                    }
                }
            }
        };
        self.ch = None;
        tx.close().await;
        end
    }

    /// Send input in pieces of at most `max_input` bytes. On failure the
    /// unsent rest is buffered for the next connection.
    async fn send_input(
        &mut self,
        tx: &mut ConnSender,
        ch: ChannelId,
        bytes: Vec<u8>,
    ) -> Result<(), Error> {
        let mut rest = &bytes[..];
        while !rest.is_empty() {
            let (piece, tail) = rest.split_at(rest.len().min(self.max_input));
            let msg = ClientMsg::Input {
                ch,
                bytes: piece.to_vec(),
            };
            if let Err(e) = tx.send(&msg).await {
                self.buffer_input(rest);
                return Err(e);
            }
            rest = tail;
        }
        Ok(())
    }

    /// Returns `Ok(Some(end))` to stop the connection.
    fn on_server_msg(&mut self, msg: ServerMsg) -> Result<Option<End>, Error> {
        match msg {
            ServerMsg::Response {
                id: ATTACH_ID,
                result,
            } => match result {
                Ok(Reply::Attached { ch, mode }) => {
                    self.ch = Some(ch);
                    self.emit(SessionEvent::Connected { mode });
                }
                Ok(other) => return Err(Error::UnexpectedReply(Box::new(other))),
                Err(e) => return Ok(Some(end_for(e)?)),
            },
            ServerMsg::Snapshot { ch, snapshot } if Some(ch) == self.ch => {
                let mut term = self.terminal.lock().unwrap_or_else(|e| e.into_inner());
                if let Applied::Reset(data) = term.apply_snapshot(&snapshot) {
                    let data = data.to_vec();
                    drop(term);
                    self.emit(SessionEvent::Reset(data));
                }
            }
            ServerMsg::Output { ch, offset, bytes } if Some(ch) == self.ch => {
                let mut term = self.terminal.lock().unwrap_or_else(|e| e.into_inner());
                if let Applied::Output(new) = term.apply_output(offset, &bytes)? {
                    let new = new.to_vec();
                    drop(term);
                    self.emit(SessionEvent::Output(new));
                }
            }
            ServerMsg::Exited { ch, exit_code } if Some(ch) == self.ch => {
                return Ok(Some(End::Exited(exit_code)));
            }
            ServerMsg::ChannelError { ch, error } if Some(ch) == self.ch => {
                if error.code == ErrorCode::InputOverflow {
                    self.emit(SessionEvent::InputRejected);
                } else {
                    return Ok(Some(end_for(error)?));
                }
            }
            ServerMsg::Error(e) => return Ok(Some(end_for(e)?)),
            _ => {}
        }
        Ok(None)
    }
}

/// How an agent error ends the connection: `Err` to reconnect.
fn end_for(e: ErrorBody) -> Result<End, Error> {
    use ErrorCode::*;
    match e.code {
        SessionNotFound | VersionMismatch | HandshakeRequired => Ok(End::Fatal(e.to_string())),
        SessionExited => Ok(End::Exited(None)),
        _ => Err(e.into()),
    }
}
