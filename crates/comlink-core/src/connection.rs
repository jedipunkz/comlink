use std::any::Any;
use std::path::PathBuf;
use std::sync::Arc;

use comlink_proto::frame::{read_frame, write_frame};
use comlink_proto::{ClientMsg, ErrorCode, PROTOCOL_VERSION, ServerMsg, decode, encode};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};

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
}

impl Error {
    /// Errors that retrying cannot fix (wrong host key, rejected key, ...).
    pub fn is_fatal(&self) -> bool {
        match self {
            Error::Ssh(e) => e.is_fatal(),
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
/// Keeps transport resources (SSH session, child process) alive.
type Keepalive = Arc<dyn Any + Send + Sync>;

pub struct ConnSender {
    w: Writer,
    _keep: Keepalive,
}

pub struct ConnReceiver {
    r: Reader,
    _keep: Keepalive,
}

impl ConnSender {
    pub async fn send(&mut self, msg: &ClientMsg) -> Result<(), Error> {
        write_frame(&mut self.w, &encode(msg)?).await?;
        Ok(())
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

/// A handshaken connection to an agent.
pub struct Connection {
    tx: ConnSender,
    rx: ConnReceiver,
    agent_version: String,
}

impl Connection {
    /// Connect to `endpoint` and perform the protocol handshake.
    pub async fn connect(endpoint: &Endpoint, client_name: &str) -> Result<Self, Error> {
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
                let (stream, session) = ssh::open(cfg).await?;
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
            w,
            _keep: Arc::clone(&keep),
        };
        let mut rx = ConnReceiver { r, _keep: keep };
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
        })
        .await
        .map_err(closed)?;
        match rx.recv().await.map_err(closed)? {
            ServerMsg::HelloAck { agent_version, .. } => Ok(Self {
                tx,
                rx,
                agent_version,
            }),
            ServerMsg::Error { code, message } => Err(Error::Agent { code, message }),
            other => Err(Error::Unexpected(Box::new(other))),
        }
    }

    pub fn agent_version(&self) -> &str {
        &self.agent_version
    }

    pub async fn send(&mut self, msg: &ClientMsg) -> Result<(), Error> {
        self.tx.send(msg).await
    }

    pub async fn recv(&mut self) -> Result<ServerMsg, Error> {
        self.rx.recv().await
    }

    /// Send a request and wait for the reply selected by `pick`.
    /// Agent `Error` messages are returned as `Err`; other messages are skipped.
    pub async fn request<T>(
        &mut self,
        msg: &ClientMsg,
        mut pick: impl FnMut(ServerMsg) -> Option<T>,
    ) -> Result<T, Error> {
        self.send(msg).await?;
        loop {
            match self.recv().await? {
                ServerMsg::Error { code, message } => return Err(Error::Agent { code, message }),
                m => {
                    if let Some(v) = pick(m) {
                        return Ok(v);
                    }
                }
            }
        }
    }

    pub async fn list_sessions(&mut self) -> Result<Vec<comlink_proto::SessionInfo>, Error> {
        self.request(&ClientMsg::ListSessions, |m| match m {
            ServerMsg::SessionList { sessions } => Some(sessions),
            _ => None,
        })
        .await
    }

    pub async fn create_session(
        &mut self,
        name: Option<String>,
        cols: u16,
        rows: u16,
        command: Option<Vec<String>>,
    ) -> Result<comlink_proto::SessionInfo, Error> {
        let msg = ClientMsg::CreateSession {
            name,
            cols,
            rows,
            command,
            env: Vec::new(),
        };
        self.request(&msg, |m| match m {
            ServerMsg::SessionCreated { session } => Some(session),
            _ => None,
        })
        .await
    }

    pub async fn kill_session(&mut self, session_id: &str) -> Result<(), Error> {
        let msg = ClientMsg::KillSession {
            session_id: session_id.to_string(),
        };
        self.request(&msg, |m| match m {
            ServerMsg::SessionKilled { session_id: id } if id == session_id => Some(()),
            _ => None,
        })
        .await
    }

    /// Close the connection.
    pub async fn close(mut self) {
        self.tx.close().await;
    }

    pub fn split(self) -> (ConnSender, ConnReceiver) {
        (self.tx, self.rx)
    }
}
