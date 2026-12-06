//! One multiplexed connection per host (DESIGN.md §4.3).
//!
//! ```text
//! HostClient ──┐                     host task
//! SessionStream┼──(commands)──▶  ├─ connect / reconnect with backoff, Ping every 15 s
//! SessionStream┘                 ├─ requests: id → waiting caller (queued while offline)
//!                                ├─ streams: ch → SessionStream state (offset, model, input)
//!                                └─ on reconnect: re-attach every stream from its offset
//! ```
//!
//! All sessions of a host share one SSH connection, one keepalive and one
//! reconnect loop, instead of one of each per session.

use crate::wait::{UserWait, timeout_excluding};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use comlink_proto::{
    ChannelId, ClientMsg, ErrorBody, ErrorCode, PaneCommand, PaneId, Reply, Request, RequestId,
    ServerMsg, SessionId, SessionInfo, SplitDirection,
};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{Instant, Interval, MissedTickBehavior, interval, sleep_until, timeout};

use crate::session::SessionEvent;
use crate::{
    AgentInfo, Backoff, ConnReceiver, ConnSender, Connection, Endpoint, Error, OffsetTracker,
    PendingInput, TerminalState,
};

pub const PING_INTERVAL: Duration = Duration::from_secs(15);
/// The connection is considered dead after this long without any message.
pub const DEAD_AFTER: Duration = Duration::from_secs(45);
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const ACK_EVERY: u64 = 64 * 1024;
const PENDING_INPUT_CAP: usize = 4096;
/// Inbound messages buffered between the reader task and the host task.
const INBOX: usize = 256;

#[derive(Debug, Clone)]
pub struct HostConfig {
    pub endpoint: Endpoint,
    pub client_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostEvent {
    Connected(AgentInfo),
    Disconnected {
        reason: String,
        retry_in: Duration,
    },
    /// Unrecoverable (host key, authentication, version). The host task
    /// has stopped.
    Fatal(String),
}

/// How a [`SessionStream`] processes output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalMode {
    /// Keep a client-side [`TerminalState`] (apps that render cells).
    Emulated,
    /// Pass bytes through only (a local terminal does the rendering).
    Raw,
}

type StreamId = u64;

enum HostCmd {
    Request(Request, oneshot::Sender<Result<Reply, Error>>),
    Attach {
        id: StreamId,
        session_id: SessionId,
        pane_id: Option<PaneId>,
        cols: u16,
        rows: u16,
        events: mpsc::UnboundedSender<SessionEvent>,
        terminal: Option<Arc<Mutex<TerminalState>>>,
    },
    Input(StreamId, Vec<u8>),
    Resize(StreamId, u16, u16),
    Detach(StreamId),
    ReconnectNow,
    Pause,
    Resume,
}

/// Handle to a host's connection. Cheap to clone. The host task stops when
/// every `HostClient` and [`SessionStream`] is dropped.
#[derive(Clone)]
pub struct HostClient {
    cmd: mpsc::UnboundedSender<HostCmd>,
    next_stream: Arc<std::sync::atomic::AtomicU64>,
    /// Set when the host task stopped on an unrecoverable error.
    fatal: Arc<OnceLock<String>>,
}

impl HostClient {
    /// Start the host task on the current tokio runtime and connect.
    pub fn spawn(cfg: HostConfig) -> (HostClient, mpsc::UnboundedReceiver<HostEvent>) {
        Self::spawn_inner(cfg, false)
    }

    fn spawn_inner(
        cfg: HostConfig,
        close_when_idle: bool,
    ) -> (HostClient, mpsc::UnboundedReceiver<HostEvent>) {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
        let fatal = Arc::new(OnceLock::new());
        let task = HostTask {
            fatal: Arc::clone(&fatal),
            cfg,
            cmd: cmd_rx,
            events: ev_tx,
            state: LinkState::Offline {
                retry_at: Instant::now(),
            },
            backoff: Backoff::default(),
            next_req: 1,
            pending: HashMap::new(),
            queued: Vec::new(),
            streams: HashMap::new(),
            channels: HashMap::new(),
            close_when_idle,
            paused: false,
        };
        tokio::spawn(task.run());
        (
            HostClient {
                cmd: cmd_tx,
                next_stream: Arc::default(),
                fatal,
            },
            ev_rx,
        )
    }

    /// Send a request, waiting for a connection if there is none yet.
    /// Fails with `Error::Closed` if the connection is lost before the
    /// response arrives (requests are not retried: they may not be
    /// idempotent), or with `Error::Fatal` if the host task stopped.
    pub async fn request(&self, body: Request) -> Result<Reply, Error> {
        let (tx, rx) = oneshot::channel();
        if self.cmd.send(HostCmd::Request(body, tx)).is_err() {
            return Err(self.stopped());
        }
        rx.await.unwrap_or_else(|_| Err(self.stopped()))
    }

    /// Why the host task is gone.
    fn stopped(&self) -> Error {
        match self.fatal.get() {
            Some(msg) => Error::Fatal(msg.clone()),
            None => Error::Closed,
        }
    }

    pub async fn list_sessions(&self) -> Result<Vec<SessionInfo>, Error> {
        match self.request(Request::ListSessions).await? {
            Reply::SessionList { sessions } => Ok(sessions),
            other => Err(Error::UnexpectedReply(Box::new(other))),
        }
    }

    pub async fn create_session(
        &self,
        name: Option<String>,
        cols: u16,
        rows: u16,
        command: Option<Vec<String>>,
    ) -> Result<SessionInfo, Error> {
        let req = Request::CreateSession {
            name,
            cols,
            rows,
            command,
            env: Vec::new(),
        };
        match self.request(req).await? {
            Reply::SessionCreated { session } => Ok(session),
            other => Err(Error::UnexpectedReply(Box::new(other))),
        }
    }

    pub async fn kill_session(&self, session_id: &str) -> Result<(), Error> {
        let req = Request::KillSession {
            session_id: session_id.to_string(),
        };
        match self.request(req).await? {
            Reply::SessionKilled => Ok(()),
            other => Err(Error::UnexpectedReply(Box::new(other))),
        }
    }

    /// Set (or with `None` remove) a session's name. Fails with
    /// [`Error::Unsupported`] if the agent is too old.
    pub async fn rename_session(
        &self,
        session_id: &str,
        name: Option<String>,
    ) -> Result<SessionInfo, Error> {
        let req = Request::RenameSession {
            session_id: session_id.to_string(),
            name,
        };
        match self.request(req).await? {
            Reply::SessionRenamed { session } => Ok(session),
            other => Err(Error::UnexpectedReply(Box::new(other))),
        }
    }

    /// The foreground program of each pane of a session. Fails with
    /// [`Error::Unsupported`] if the agent is too old.
    pub async fn pane_commands(&self, session_id: &str) -> Result<Vec<PaneCommand>, Error> {
        let req = Request::PaneCommands {
            session_id: session_id.to_string(),
        };
        match self.request(req).await? {
            Reply::PaneCommands { panes } => Ok(panes),
            other => Err(Error::UnexpectedReply(Box::new(other))),
        }
    }

    fn pane_created(reply: Reply) -> Result<(SessionInfo, PaneId), Error> {
        match reply {
            Reply::PaneCreated { session, pane_id } => Ok((session, pane_id)),
            other => Err(Error::UnexpectedReply(Box::new(other))),
        }
    }

    /// Add a window running `command` (`None`: the shell) to a session.
    /// Returns the session after the change and the new pane.
    pub async fn create_window(
        &self,
        session_id: &str,
        name: Option<String>,
        cols: u16,
        rows: u16,
        command: Option<Vec<String>>,
    ) -> Result<(SessionInfo, PaneId), Error> {
        let req = Request::CreateWindow {
            session_id: session_id.to_string(),
            name,
            cols,
            rows,
            command,
            env: Vec::new(),
        };
        Self::pane_created(self.request(req).await?)
    }

    /// Split a pane. Returns the session after the change and the new pane.
    pub async fn split_pane(
        &self,
        pane_id: &str,
        direction: SplitDirection,
        cols: u16,
        rows: u16,
        command: Option<Vec<String>>,
    ) -> Result<(SessionInfo, PaneId), Error> {
        let req = Request::SplitPane {
            pane_id: pane_id.to_string(),
            direction,
            cols,
            rows,
            command,
            env: Vec::new(),
        };
        Self::pane_created(self.request(req).await?)
    }

    /// Make a pane and its window the active ones of their session.
    pub async fn select_pane(&self, pane_id: &str) -> Result<(), Error> {
        let req = Request::SelectPane {
            pane_id: pane_id.to_string(),
        };
        match self.request(req).await? {
            Reply::PaneSelected => Ok(()),
            other => Err(Error::UnexpectedReply(Box::new(other))),
        }
    }

    /// Kill a pane and remove it. Resolves once it has exited.
    pub async fn kill_pane(&self, pane_id: &str) -> Result<(), Error> {
        let req = Request::KillPane {
            pane_id: pane_id.to_string(),
        };
        match self.request(req).await? {
            Reply::PaneKilled => Ok(()),
            other => Err(Error::UnexpectedReply(Box::new(other))),
        }
    }

    /// Attach to a session's active pane and keep it attached across
    /// reconnects (to the same pane, even if another becomes active).
    pub fn attach(
        &self,
        session_id: impl Into<SessionId>,
        cols: u16,
        rows: u16,
        mode: TerminalMode,
    ) -> (SessionStream, mpsc::UnboundedReceiver<SessionEvent>) {
        self.attach_pane(session_id, None, cols, rows, mode)
    }

    /// Attach to pane `pane_id` of a session (`None`: its active pane).
    pub fn attach_pane(
        &self,
        session_id: impl Into<SessionId>,
        pane_id: Option<PaneId>,
        cols: u16,
        rows: u16,
        mode: TerminalMode,
    ) -> (SessionStream, mpsc::UnboundedReceiver<SessionEvent>) {
        let id = self
            .next_stream
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
        let terminal = (mode == TerminalMode::Emulated)
            .then(|| Arc::new(Mutex::new(TerminalState::new(cols, rows))));
        let attach = HostCmd::Attach {
            id,
            session_id: session_id.into(),
            pane_id,
            cols,
            rows,
            events: ev_tx.clone(),
            terminal: terminal.clone(),
        };
        if self.cmd.send(attach).is_err() {
            let reason = self.stopped().to_string();
            let _ = ev_tx.send(SessionEvent::Fatal(reason));
        }
        let stream = SessionStream {
            inner: Arc::new(StreamInner {
                id,
                cmd: self.cmd.clone(),
                terminal,
            }),
        };
        (stream, ev_rx)
    }

    /// Drop the connection (if any) and reconnect immediately, e.g. on a
    /// network change.
    pub fn reconnect_now(&self) {
        let _ = self.cmd.send(HostCmd::ReconnectNow);
    }

    /// Disconnect and stop reconnecting (and pinging) until [`resume`],
    /// e.g. while the app is in the background. Attached streams and
    /// queued requests are kept; after `resume` the streams re-attach from
    /// their offsets, so a resume is an incremental catch-up.
    ///
    /// [`resume`]: Self::resume
    pub fn pause(&self) {
        let _ = self.cmd.send(HostCmd::Pause);
    }

    /// Connect again now after [`pause`](Self::pause). No-op if not paused.
    pub fn resume(&self) {
        let _ = self.cmd.send(HostCmd::Resume);
    }
}

/// Start a host task that stops once its only stream is detached
/// ([`crate::session::spawn`]).
pub(crate) fn spawn_single(cfg: HostConfig) -> HostClient {
    HostClient::spawn_inner(cfg, true).0
}

struct StreamInner {
    id: StreamId,
    cmd: mpsc::UnboundedSender<HostCmd>,
    terminal: Option<Arc<Mutex<TerminalState>>>,
}

impl Drop for StreamInner {
    fn drop(&mut self) {
        let _ = self.cmd.send(HostCmd::Detach(self.id));
    }
}

/// One attached pane. Cheap to clone; dropping the last clone detaches
/// (the pane keeps running on the agent).
#[derive(Clone)]
pub struct SessionStream {
    inner: Arc<StreamInner>,
}

impl SessionStream {
    /// Send input. While offline, up to 4 KiB is buffered and sent after the
    /// next attach; beyond that `InputDropped` is reported.
    pub fn input(&self, bytes: Vec<u8>) {
        let _ = self.inner.cmd.send(HostCmd::Input(self.inner.id, bytes));
    }

    pub fn resize(&self, cols: u16, rows: u16) {
        let _ = self
            .inner
            .cmd
            .send(HostCmd::Resize(self.inner.id, cols, rows));
    }

    /// Detach now. The event stream ends.
    pub fn detach(&self) {
        let _ = self.inner.cmd.send(HostCmd::Detach(self.inner.id));
    }

    /// Reconnect the host's connection (all its streams) immediately.
    pub fn reconnect_now(&self) {
        let _ = self.inner.cmd.send(HostCmd::ReconnectNow);
    }

    /// Client-side terminal model ([`TerminalMode::Emulated`] only).
    pub fn terminal(&self) -> Option<Arc<Mutex<TerminalState>>> {
        self.inner.terminal.clone()
    }
}

// ---------------------------------------------------------------------------
// Host task

struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct Link {
    out: mpsc::UnboundedSender<ClientMsg>,
    inbox: mpsc::Receiver<Result<ServerMsg, Error>>,
    info: AgentInfo,
    last_rx: Instant,
    ping: Interval,
    nonce: u64,
    _reader: AbortOnDrop,
}

impl Link {
    fn new(conn: Connection) -> Self {
        let info = conn.info().clone();
        let (tx, rx) = conn.split();
        let (out, out_rx) = mpsc::unbounded_channel();
        // Writer: flushes what is queued, then closes; ends on its own when
        // `out` is dropped. Bounded by DEAD_AFTER per message so a dead
        // network does not leak it.
        tokio::spawn(write_loop(tx, out_rx));
        let (in_tx, inbox) = mpsc::channel(INBOX);
        let reader = tokio::spawn(read_loop(rx, in_tx));
        let mut ping = interval(PING_INTERVAL);
        ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
        ping.reset();
        Link {
            out,
            inbox,
            info,
            last_rx: Instant::now(),
            ping,
            nonce: 0,
            _reader: AbortOnDrop(reader),
        }
    }

    fn send(&self, msg: ClientMsg) {
        let _ = self.out.send(msg);
    }
}

/// Writes queued messages; a burst is flushed once, when the queue is empty.
async fn write_loop(mut tx: ConnSender, mut rx: mpsc::UnboundedReceiver<ClientMsg>) {
    while let Some(mut msg) = rx.recv().await {
        loop {
            if !matches!(timeout(DEAD_AFTER, tx.queue(&msg)).await, Ok(Ok(()))) {
                return;
            }
            match rx.try_recv() {
                Ok(next) => msg = next,
                Err(_) => break,
            }
        }
        if !matches!(timeout(DEAD_AFTER, tx.flush()).await, Ok(Ok(()))) {
            return;
        }
    }
    let _ = timeout(Duration::from_secs(1), tx.close()).await;
}

async fn read_loop(mut rx: ConnReceiver, inbox: mpsc::Sender<Result<ServerMsg, Error>>) {
    loop {
        let msg = rx.recv().await;
        let end = msg.is_err();
        if inbox.send(msg).await.is_err() || end {
            return;
        }
    }
}

enum LinkState {
    Offline {
        retry_at: Instant,
    },
    Connecting {
        result: oneshot::Receiver<Result<Connection, Error>>,
    },
    Online(Link),
}

enum Wake {
    Cmd(Option<HostCmd>),
    Retry,
    Connected(Result<Connection, Error>),
    Msg(Result<ServerMsg, Error>),
    Ping,
}

/// What a pending request id is for.
enum Pending {
    User(oneshot::Sender<Result<Reply, Error>>),
    Attach(StreamId),
    Detach,
}

struct Stream {
    session_id: SessionId,
    /// Set by the first attach, so a reconnect gets the same pane.
    pane_id: Option<PaneId>,
    cols: u16,
    rows: u16,
    events: mpsc::UnboundedSender<SessionEvent>,
    terminal: Option<Arc<Mutex<TerminalState>>>,
    tracker: OffsetTracker,
    pending_input: PendingInput,
    /// Channel on the current connection, once attached.
    ch: Option<ChannelId>,
    last_ack: u64,
}

impl Stream {
    fn emit(&self, ev: SessionEvent) {
        let _ = self.events.send(ev);
    }
}

/// How an agent error affects a stream.
enum StreamEnd {
    Fatal(String),
    Exited(Option<u32>),
    /// Recoverable: attach again.
    Retry(Error),
}

fn classify(e: ErrorBody) -> StreamEnd {
    use ErrorCode::*;
    match e.code {
        SessionNotFound | PaneNotFound | VersionMismatch | HandshakeRequired => {
            StreamEnd::Fatal(e.to_string())
        }
        SessionExited => StreamEnd::Exited(None),
        _ => StreamEnd::Retry(e.into()),
    }
}

struct HostTask {
    cfg: HostConfig,
    cmd: mpsc::UnboundedReceiver<HostCmd>,
    events: mpsc::UnboundedSender<HostEvent>,
    state: LinkState,
    backoff: Backoff,
    next_req: RequestId,
    pending: HashMap<RequestId, Pending>,
    /// User requests waiting for a connection.
    queued: Vec<(Request, oneshot::Sender<Result<Reply, Error>>)>,
    streams: HashMap<StreamId, Stream>,
    channels: HashMap<ChannelId, StreamId>,
    close_when_idle: bool,
    /// Disconnected on purpose ([`HostClient::pause`]): no reconnects.
    paused: bool,
    fatal: Arc<OnceLock<String>>,
}

/// Whether the agent can handle `body` (requests that need a feature).
fn supports(info: &AgentInfo, body: &Request) -> bool {
    match body {
        Request::RenameSession { .. } => info
            .features
            .iter()
            .any(|f| f == comlink_proto::FEATURE_RENAME_SESSION),
        Request::PaneCommands { .. } => info
            .features
            .iter()
            .any(|f| f == comlink_proto::FEATURE_PANE_COMMANDS),
        _ => true,
    }
}

async fn wait_state(state: &mut LinkState) -> Wake {
    match state {
        LinkState::Offline { retry_at } => {
            sleep_until(*retry_at).await;
            Wake::Retry
        }
        LinkState::Connecting { result } => match result.await {
            Ok(r) => Wake::Connected(r),
            Err(_) => Wake::Connected(Err(Error::Closed)),
        },
        LinkState::Online(link) => tokio::select! {
            msg = link.inbox.recv() => Wake::Msg(msg.unwrap_or(Err(Error::Closed))),
            _ = link.ping.tick() => Wake::Ping,
        },
    }
}

impl HostTask {
    async fn run(mut self) {
        loop {
            let wake = tokio::select! {
                cmd = self.cmd.recv() => Wake::Cmd(cmd),
                w = wait_state(&mut self.state), if !self.paused => w,
            };
            let keep_going = match wake {
                Wake::Cmd(None) => false,
                Wake::Cmd(Some(cmd)) => self.on_cmd(cmd),
                Wake::Retry => {
                    self.start_connect();
                    true
                }
                Wake::Connected(Ok(conn)) => {
                    self.on_connected(conn);
                    true
                }
                Wake::Connected(Err(e)) if e.is_fatal() => {
                    self.fatal(e.to_string());
                    false
                }
                Wake::Connected(Err(e)) => {
                    self.lost(e);
                    true
                }
                Wake::Msg(Ok(msg)) => self.on_msg(msg),
                Wake::Msg(Err(e)) => {
                    self.lost(e);
                    true
                }
                Wake::Ping => {
                    self.on_ping();
                    true
                }
            };
            if !keep_going {
                return;
            }
        }
    }

    fn link(&self) -> Option<&Link> {
        match &self.state {
            LinkState::Online(l) => Some(l),
            _ => None,
        }
    }

    fn start_connect(&mut self) {
        let (tx, rx) = oneshot::channel();
        let endpoint = self.cfg.endpoint.clone();
        let name = self.cfg.client_name.clone();
        tokio::spawn(async move {
            // A host key question may take longer than the network steps
            // are allowed to (#66).
            let wait = UserWait::default();
            let connect = Connection::connect_with(&endpoint, &name, &wait);
            let r = match timeout_excluding(CONNECT_TIMEOUT, &wait, connect).await {
                Ok(r) => r,
                Err(_) => Err(Error::Timeout),
            };
            let _ = tx.send(r);
        });
        self.state = LinkState::Connecting { result: rx };
    }

    fn next_id(&mut self) -> RequestId {
        let id = self.next_req;
        self.next_req = self.next_req.checked_add(1).unwrap_or(1);
        id
    }

    /// Send a request on the current link. Returns `false` if offline.
    fn send_request(&mut self, body: Request, purpose: Pending) -> Result<(), Pending> {
        let id = self.next_id();
        match &self.state {
            // Older agents cannot decode it; answer here instead.
            LinkState::Online(link) if !supports(&link.info, &body) => {
                if let Pending::User(tx) = purpose {
                    let _ = tx.send(Err(Error::Unsupported(format!(
                        "comlink-agent {} cannot do this; update it on the server",
                        link.info.agent_version
                    ))));
                }
                Ok(())
            }
            LinkState::Online(link) => {
                link.send(ClientMsg::Request { id, body });
                self.pending.insert(id, purpose);
                Ok(())
            }
            _ => Err(purpose),
        }
    }

    fn on_connected(&mut self, conn: Connection) {
        let link = Link::new(conn);
        let info = link.info.clone();
        self.state = LinkState::Online(link);
        self.backoff.reset();
        let _ = self.events.send(HostEvent::Connected(info));
        for (body, reply) in std::mem::take(&mut self.queued) {
            let _ = self.send_request(body, Pending::User(reply));
        }
        let ids: Vec<StreamId> = self.streams.keys().copied().collect();
        for id in ids {
            self.attach(id);
        }
    }

    fn attach(&mut self, id: StreamId) {
        let Some(s) = self.streams.get(&id) else {
            return;
        };
        let body = Request::Attach {
            session_id: s.session_id.clone(),
            pane_id: s.pane_id.clone(),
            last_offset: s.tracker.offset(),
            cols: s.cols,
            rows: s.rows,
        };
        let _ = self.send_request(body, Pending::Attach(id));
    }

    /// Detach the stream's current channel and attach again from its offset
    /// (after an output gap or a recoverable attach error).
    fn reattach(&mut self, id: StreamId) {
        if let Some(ch) = self.streams.get_mut(&id).and_then(|s| s.ch.take()) {
            self.channels.remove(&ch);
            let _ = self.send_request(Request::Detach { ch }, Pending::Detach);
        }
        self.attach(id);
    }

    /// The connection is gone: fail in-flight requests, mark streams
    /// detached, and schedule a reconnect.
    fn lost(&mut self, e: Error) {
        let delay = self.backoff.next_delay();
        self.drop_link();
        self.state = LinkState::Offline {
            retry_at: Instant::now() + delay,
        };
        let reason = e.to_string();
        for s in self.streams.values() {
            s.emit(SessionEvent::Disconnected {
                reason: reason.clone(),
                retry_in: delay,
            });
        }
        let _ = self.events.send(HostEvent::Disconnected {
            reason,
            retry_in: delay,
        });
    }

    fn drop_link(&mut self) {
        for (_, p) in self.pending.drain() {
            if let Pending::User(tx) = p {
                let _ = tx.send(Err(Error::Closed));
            }
        }
        self.channels.clear();
        for s in self.streams.values_mut() {
            s.ch = None;
        }
        self.state = LinkState::Offline {
            retry_at: Instant::now(),
        };
    }

    fn fatal(&mut self, msg: String) {
        let _ = self.fatal.set(msg.clone());
        // Commands sent from now on see the closed channel and the message.
        self.cmd.close();
        while let Ok(cmd) = self.cmd.try_recv() {
            match cmd {
                HostCmd::Request(_, tx) => {
                    let _ = tx.send(Err(Error::Fatal(msg.clone())));
                }
                HostCmd::Attach { events, .. } => {
                    let _ = events.send(SessionEvent::Fatal(msg.clone()));
                }
                _ => {}
            }
        }
        for s in self.streams.values() {
            s.emit(SessionEvent::Fatal(msg.clone()));
        }
        self.streams.clear();
        for (_, p) in self.pending.drain() {
            if let Pending::User(tx) = p {
                let _ = tx.send(Err(Error::Fatal(msg.clone())));
            }
        }
        for (_, tx) in self.queued.drain(..) {
            let _ = tx.send(Err(Error::Fatal(msg.clone())));
        }
        let _ = self.events.send(HostEvent::Fatal(msg));
    }

    fn on_ping(&mut self) {
        let LinkState::Online(link) = &mut self.state else {
            return;
        };
        if link.last_rx.elapsed() >= DEAD_AFTER {
            self.lost(Error::Timeout);
            return;
        }
        link.nonce = link.nonce.wrapping_add(1);
        link.send(ClientMsg::Ping { nonce: link.nonce });
    }

    /// Returns `false` to stop the task.
    fn on_cmd(&mut self, cmd: HostCmd) -> bool {
        match cmd {
            HostCmd::Request(body, reply) => {
                if let Err(Pending::User(reply)) =
                    self.send_request(body.clone(), Pending::User(reply))
                {
                    self.queued.push((body, reply));
                }
            }
            HostCmd::Attach {
                id,
                session_id,
                pane_id,
                cols,
                rows,
                events,
                terminal,
            } => {
                self.streams.insert(
                    id,
                    Stream {
                        session_id,
                        pane_id,
                        cols,
                        rows,
                        events,
                        terminal,
                        tracker: OffsetTracker::default(),
                        pending_input: PendingInput::new(PENDING_INPUT_CAP),
                        ch: None,
                        last_ack: 0,
                    },
                );
                self.attach(id);
            }
            HostCmd::Input(id, bytes) => self.input(id, bytes),
            HostCmd::Resize(id, cols, rows) => {
                let Some(s) = self.streams.get_mut(&id) else {
                    return true;
                };
                s.cols = cols;
                s.rows = rows;
                if let Some(t) = &s.terminal {
                    t.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .resize(cols, rows);
                }
                // Before the attach completes, the size goes with the Attach.
                if let (Some(ch), LinkState::Online(link)) = (s.ch, &self.state) {
                    link.send(ClientMsg::Resize { ch, cols, rows });
                }
            }
            HostCmd::Detach(id) => {
                if let Some(ch) = self.streams.remove(&id).and_then(|s| s.ch) {
                    self.channels.remove(&ch);
                    let _ = self.send_request(Request::Detach { ch }, Pending::Detach);
                }
                if self.close_when_idle && self.streams.is_empty() {
                    // Dropping the link lets the writer flush the Detach.
                    return false;
                }
            }
            HostCmd::ReconnectNow => {
                if !self.paused && !matches!(self.state, LinkState::Connecting { .. }) {
                    self.drop_link();
                    self.backoff.reset();
                    self.start_connect();
                }
            }
            HostCmd::Pause => {
                // Dropping a link closes it; dropping an in-flight connect
                // discards its result.
                self.paused = true;
                self.drop_link();
            }
            HostCmd::Resume => {
                if self.paused {
                    self.paused = false;
                    self.backoff.reset();
                    self.start_connect();
                }
            }
        }
        true
    }

    fn input(&mut self, id: StreamId, bytes: Vec<u8>) {
        let max = self
            .link()
            .map_or(usize::MAX, |l| (l.info.limits.max_input as usize).max(1));
        let Some(s) = self.streams.get_mut(&id) else {
            return;
        };
        let (Some(ch), LinkState::Online(link)) = (s.ch, &self.state) else {
            if !s.pending_input.push(&bytes) {
                s.emit(SessionEvent::InputDropped(bytes.len()));
            }
            return;
        };
        for piece in bytes.chunks(max) {
            link.send(ClientMsg::Input {
                ch,
                bytes: piece.to_vec(),
            });
        }
    }

    /// Returns `false` to stop the task.
    fn on_msg(&mut self, msg: ServerMsg) -> bool {
        if let LinkState::Online(link) = &mut self.state {
            link.last_rx = Instant::now();
        }
        match msg {
            ServerMsg::Response { id, result } => self.on_response(id, result),
            ServerMsg::Snapshot { ch, snapshot } => {
                if let Some(s) = self.stream_of(ch) {
                    s.tracker.reset(snapshot.offset);
                    if let Some(t) = &s.terminal {
                        t.lock().unwrap_or_else(|e| e.into_inner()).reset(&snapshot);
                    }
                    s.emit(SessionEvent::Reset(snapshot.data));
                }
            }
            ServerMsg::Output { ch, offset, bytes } => self.on_output(ch, offset, &bytes),
            ServerMsg::Exited { ch, exit_code } => {
                if let Some(id) = self.channels.remove(&ch)
                    && let Some(s) = self.streams.remove(&id)
                {
                    s.emit(SessionEvent::Exited { exit_code });
                }
                return self.keep_running();
            }
            ServerMsg::ChannelError { ch, error } => {
                if error.code == ErrorCode::InputOverflow {
                    if let Some(s) = self.stream_of(ch) {
                        s.emit(SessionEvent::InputRejected);
                    }
                } else if let Some(&id) = self.channels.get(&ch) {
                    self.end_stream(id, classify(error));
                    return self.keep_running();
                }
            }
            ServerMsg::Pong { .. } => {}
            ServerMsg::Error(e) => match classify(e) {
                StreamEnd::Fatal(m) => {
                    self.fatal(m);
                    return false;
                }
                StreamEnd::Exited(_) => {}
                StreamEnd::Retry(e) => self.lost(e),
            },
            ServerMsg::HelloAck { .. } => {}
        }
        true
    }

    fn keep_running(&self) -> bool {
        !(self.close_when_idle && self.streams.is_empty())
    }

    fn stream_of(&mut self, ch: ChannelId) -> Option<&mut Stream> {
        let id = self.channels.get(&ch)?;
        self.streams.get_mut(id)
    }

    fn on_output(&mut self, ch: ChannelId, offset: u64, bytes: &[u8]) {
        let Some(&id) = self.channels.get(&ch) else {
            return;
        };
        let Some(s) = self.streams.get_mut(&id) else {
            return;
        };
        let new = match s.tracker.accept(offset, bytes) {
            Ok(new) => new,
            // Missing bytes: resume from the last good offset.
            Err(_) => {
                self.reattach(id);
                return;
            }
        };
        if !new.is_empty() {
            if let Some(t) = &s.terminal {
                t.lock().unwrap_or_else(|e| e.into_inner()).process(new);
            }
            s.emit(SessionEvent::Output(new.to_vec()));
        }
        if let (Some(off), LinkState::Online(link)) = (s.tracker.offset(), &self.state)
            && off - s.last_ack.min(off) >= ACK_EVERY
        {
            s.last_ack = off;
            link.send(ClientMsg::Ack { ch, offset: off });
        }
    }

    fn on_response(&mut self, id: RequestId, result: Result<Reply, ErrorBody>) {
        match self.pending.remove(&id) {
            None | Some(Pending::Detach) => {}
            Some(Pending::User(tx)) => {
                let _ = tx.send(result.map_err(Error::from));
            }
            Some(Pending::Attach(sid)) => match result {
                Ok(Reply::Attached { ch, pane_id, mode }) => {
                    let max = self
                        .link()
                        .map_or(usize::MAX, |l| (l.info.limits.max_input as usize).max(1));
                    let Some(s) = self.streams.get_mut(&sid) else {
                        // Detached while the attach was in flight.
                        let _ = self.send_request(Request::Detach { ch }, Pending::Detach);
                        return;
                    };
                    s.ch = Some(ch);
                    s.pane_id = Some(pane_id);
                    self.channels.insert(ch, sid);
                    s.emit(SessionEvent::Connected { mode });
                    let typed = s.pending_input.take();
                    if let LinkState::Online(link) = &self.state {
                        for piece in typed.chunks(max) {
                            link.send(ClientMsg::Input {
                                ch,
                                bytes: piece.to_vec(),
                            });
                        }
                    }
                }
                Ok(other) => self.end_stream(
                    sid,
                    StreamEnd::Fatal(format!("unexpected reply to Attach: {other:?}")),
                ),
                Err(e) => self.end_stream(sid, classify(e)),
            },
        }
    }

    fn end_stream(&mut self, id: StreamId, end: StreamEnd) {
        let ev = match end {
            StreamEnd::Fatal(m) => SessionEvent::Fatal(m),
            StreamEnd::Exited(code) => SessionEvent::Exited { exit_code: code },
            StreamEnd::Retry(e) => {
                if let Some(s) = self.streams.get(&id) {
                    s.emit(SessionEvent::Disconnected {
                        reason: e.to_string(),
                        retry_in: Duration::ZERO,
                    });
                }
                self.reattach(id);
                return;
            }
        };
        if let Some(s) = self.streams.remove(&id) {
            if let Some(ch) = s.ch {
                self.channels.remove(&ch);
            }
            s.emit(ev);
        }
    }
}
