use crate::wait::UserWait;
use std::any::Any;
use std::path::PathBuf;
use std::sync::Arc;

use comlink_proto::frame::{encode_frame, read_frame};
use comlink_proto::{
    ClientMsg, ErrorBody, ErrorCode, Limits, PROTOCOL_VERSION, Reply, Request, RequestId,
    ServerMsg, decode,
};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, BufWriter};

use crate::ssh::{self, SshConfig};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("i/o: {0}")]
    Io(#[from] std::io::Error),
    #[error("codec: {0}")]
    Codec(#[from] comlink_proto::CodecError),
    #[error("agent error {code:?}: {message}")]
    Agent { code: ErrorCode, message: String },
    #[error("unexpected message: {0:?}")]
    Unexpected(Box<ServerMsg>),
    #[error("unexpected reply: {0:?}")]
    UnexpectedReply(Box<Reply>),
    #[error("connection closed")]
    Closed,
    #[error(
        "connection closed during handshake; is the agent installed on the server? (agent command: {command})"
    )]
    ClosedDuringHandshake { command: String },
    #[error("timed out")]
    Timeout,
    #[error("output gap: have offset {have}, got output at {got}")]
    OutputGap { have: u64, got: u64 },
    #[error(transparent)]
    Ssh(#[from] ssh::SshError),
    /// The host client stopped after an unrecoverable error.
    #[error("{0}")]
    Fatal(String),
    /// The agent does not support the request (it is too old).
    #[error("{0}")]
    Unsupported(String),
}

impl From<ErrorBody> for Error {
    fn from(e: ErrorBody) -> Self {
        Error::Agent {
            code: e.code,
            message: e.message,
        }
    }
}

impl Error {
    /// Errors that retrying cannot fix (wrong host key, rejected key, ...).
    pub fn is_fatal(&self) -> bool {
        match self {
            Error::Ssh(e) => e.is_fatal(),
            Error::Fatal(_) => true,
            Error::Agent { code, .. } => matches!(
                code,
                ErrorCode::VersionMismatch | ErrorCode::HandshakeRequired
            ),
            _ => false,
        }
    }
}

/// Where to reach an agent.
#[derive(Clone)]
pub enum Endpoint {
    /// The daemon socket on this machine.
    Unix(PathBuf),
    /// A local command whose stdin/stdout speak the protocol, e.g.
    /// `comlink-agent bridge` (starts the daemon on demand).
    Command(Vec<String>),
    /// `agent_command` run over SSH (DESIGN.md §6).
    Ssh(Arc<SshConfig>),
}

impl std::fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Endpoint::Unix(p) => write!(f, "unix:{}", p.display()),
            Endpoint::Command(c) => write!(f, "command:{}", c.join(" ")),
            Endpoint::Ssh(s) => write!(f, "ssh://{}@{}:{}", s.user, s.host, s.port),
        }
    }
}

impl Endpoint {
    fn describe_command(&self) -> String {
        match self {
            Endpoint::Unix(p) => p.display().to_string(),
            Endpoint::Command(c) => c.join(" "),
            Endpoint::Ssh(s) => s.agent_command.clone(),
        }
    }
}

type Reader = Box<dyn AsyncRead + Send + Unpin>;
type Writer = Box<dyn AsyncWrite + Send + Unpin>;
/// Read and write buffer of a connection.
const IO_BUF: usize = 64 * 1024;
/// Keeps transport resources (SSH session, child process) alive.
type Keepalive = Arc<dyn Any + Send + Sync>;

pub struct ConnSender {
    w: BufWriter<Writer>,
    _keep: Keepalive,
}

pub struct ConnReceiver {
    r: BufReader<Reader>,
    _keep: Keepalive,
}

impl ConnSender {
    /// Send `msg` now.
    pub async fn send(&mut self, msg: &ClientMsg) -> Result<(), Error> {
        self.queue(msg).await?;
        self.flush().await
    }

    /// Buffer `msg`; it is sent by [`flush`](Self::flush) or once the buffer
    /// fills. Lets a burst of messages go out in one write (#8).
    pub async fn queue(&mut self, msg: &ClientMsg) -> Result<(), Error> {
        self.w.write_all(&encode_frame(msg)?).await?;
        Ok(())
    }

    pub async fn flush(&mut self) -> Result<(), Error> {
        self.w.flush().await?;
        Ok(())
    }

    pub async fn request(&mut self, id: RequestId, body: Request) -> Result<(), Error> {
        self.send(&ClientMsg::Request { id, body }).await
    }

    pub async fn close(&mut self) {
        let _ = self.w.shutdown().await;
    }
}

impl ConnReceiver {
    /// Next agent message. `Err(Closed)` when the connection ends.
    pub async fn recv(&mut self) -> Result<ServerMsg, Error> {
        match read_frame(&mut self.r).await {
            Ok(Some(b)) => Ok(decode(&b)?),
            Ok(None) => Err(Error::Closed),
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => Err(Error::Closed),
            Err(e) => Err(e.into()),
        }
    }
}

/// Kills the child when the connection is dropped.
struct ChildGuard(std::sync::Mutex<tokio::process::Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Ok(mut c) = self.0.lock() {
            let _ = c.start_kill();
        }
    }
}

/// What the agent announced in its handshake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentInfo {
    pub agent_version: String,
    /// Optional features enabled on this connection.
    pub features: Vec<String>,
    pub limits: Limits,
}

/// A handshaken connection to an agent, used by one owner at a time.
///
/// [`Connection::request`] waits for the response with its id and discards
/// other messages; use [`Connection::split`] to handle stream messages.
pub struct Connection {
    tx: ConnSender,
    rx: ConnReceiver,
    info: AgentInfo,
    next_id: RequestId,
}

impl Connection {
    /// Connect to `endpoint` and perform the protocol handshake.
    pub async fn connect(endpoint: &Endpoint, client_name: &str) -> Result<Self, Error> {
        Self::connect_with(endpoint, client_name, &UserWait::default()).await
    }

    /// Like [`Connection::connect`]; time spent on host key questions is
    /// recorded in `wait`, so a caller's timeout can leave it out.
    pub async fn connect_with(
        endpoint: &Endpoint,
        client_name: &str,
        wait: &UserWait,
    ) -> Result<Self, Error> {
        let (r, w, keep): (Reader, Writer, Keepalive) = match endpoint {
            Endpoint::Unix(path) => {
                let s = tokio::net::UnixStream::connect(path).await?;
                let (r, w) = s.into_split();
                (Box::new(r), Box::new(w), Arc::new(()))
            }
            Endpoint::Command(argv) => {
                let (prog, args) = argv
                    .split_first()
                    .ok_or_else(|| std::io::Error::other("empty agent command"))?;
                let mut child = tokio::process::Command::new(prog)
                    .args(args)
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::inherit())
                    .kill_on_drop(true)
                    .spawn()?;
                let w = child.stdin.take().expect("piped stdin");
                let r = child.stdout.take().expect("piped stdout");
                (
                    Box::new(r),
                    Box::new(w),
                    Arc::new(ChildGuard(std::sync::Mutex::new(child))),
                )
            }
            Endpoint::Ssh(cfg) => {
                let (stream, session) = ssh::open(cfg, wait).await?;
                let (r, w) = tokio::io::split(stream);
                (Box::new(r), Box::new(w), session)
            }
        };
        Self::handshake(r, w, keep, client_name, endpoint.describe_command()).await
    }

    /// Handshake over an already connected stream (tests, custom transports).
    pub async fn from_stream<S>(stream: S, client_name: &str) -> Result<Self, Error>
    where
        S: AsyncRead + AsyncWrite + Send + 'static,
    {
        let (r, w) = tokio::io::split(stream);
        Self::handshake(
            Box::new(r),
            Box::new(w),
            Arc::new(()),
            client_name,
            "stream".into(),
        )
        .await
    }

    async fn handshake(
        r: Reader,
        w: Writer,
        keep: Keepalive,
        client_name: &str,
        command: String,
    ) -> Result<Self, Error> {
        let mut tx = ConnSender {
            w: BufWriter::with_capacity(IO_BUF, w),
            _keep: Arc::clone(&keep),
        };
        let mut rx = ConnReceiver {
            r: BufReader::with_capacity(IO_BUF, r),
            _keep: keep,
        };
        let closed = |e: Error| match e {
            Error::Closed => Error::ClosedDuringHandshake {
                command: command.clone(),
            },
            Error::Io(ref io) if io.kind() == std::io::ErrorKind::BrokenPipe => {
                Error::ClosedDuringHandshake {
                    command: command.clone(),
                }
            }
            e => e,
        };
        tx.send(&ClientMsg::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_name: client_name.to_string(),
            features: vec![
                comlink_proto::FEATURE_RENAME_SESSION.into(),
                comlink_proto::FEATURE_PANE_COMMANDS.into(),
            ],
        })
        .await
        .map_err(closed)?;
        match rx.recv().await.map_err(closed)? {
            ServerMsg::HelloAck {
                agent_version,
                features,
                limits,
                ..
            } => Ok(Self {
                tx,
                rx,
                info: AgentInfo {
                    agent_version,
                    features,
                    limits,
                },
                next_id: 1,
            }),
            ServerMsg::Error(e) => Err(e.into()),
            other => Err(Error::Unexpected(Box::new(other))),
        }
    }

    pub fn agent_version(&self) -> &str {
        &self.info.agent_version
    }

    pub fn info(&self) -> &AgentInfo {
        &self.info
    }

    pub async fn send(&mut self, msg: &ClientMsg) -> Result<(), Error> {
        self.tx.send(msg).await
    }

    pub async fn recv(&mut self) -> Result<ServerMsg, Error> {
        self.rx.recv().await
    }

    /// Send a request and wait for its response. Messages that are not the
    /// response (stream data of channels attached through this connection)
    /// are discarded.
    pub async fn request(&mut self, body: Request) -> Result<Reply, Error> {
        let id = self.next_id;
        self.next_id = self.next_id.checked_add(1).unwrap_or(1);
        self.tx.request(id, body).await?;
        loop {
            match self.recv().await? {
                ServerMsg::Response { id: rid, result } if rid == id => return Ok(result?),
                ServerMsg::Error(e) => return Err(e.into()),
                _ => {}
            }
        }
    }

    pub async fn list_sessions(&mut self) -> Result<Vec<comlink_proto::SessionInfo>, Error> {
        match self.request(Request::ListSessions).await? {
            Reply::SessionList { sessions } => Ok(sessions),
            other => Err(Error::UnexpectedReply(Box::new(other))),
        }
    }

    pub async fn create_session(
        &mut self,
        name: Option<String>,
        cols: u16,
        rows: u16,
        command: Option<Vec<String>>,
    ) -> Result<comlink_proto::SessionInfo, Error> {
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

    /// Kill a session. Resolves once it has exited (up to a few seconds
    /// while the agent escalates signals).
    pub async fn kill_session(&mut self, session_id: &str) -> Result<(), Error> {
        let req = Request::KillSession {
            session_id: session_id.to_string(),
        };
        match self.request(req).await? {
            Reply::SessionKilled => Ok(()),
            other => Err(Error::UnexpectedReply(Box::new(other))),
        }
    }

    /// Close the connection.
    pub async fn close(mut self) {
        self.tx.close().await;
    }

    pub fn split(self) -> (ConnSender, ConnReceiver) {
        (self.tx, self.rx)
    }
}
