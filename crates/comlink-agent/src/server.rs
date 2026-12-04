//! Unix-socket server and per-connection protocol handling (DESIGN.md §6).

use std::collections::HashMap;
use std::sync::Arc;

use comlink_proto::frame::{read_frame, write_frame};
use comlink_proto::{
    ClientMsg, ErrorCode, PROTOCOL_VERSION, ResumeMode, ServerMsg, SessionId, decode, encode,
};
use nix::unistd::Uid;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::UnixListener;
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;

use crate::session::{Event, Resume, Session, SessionManager, SpawnRequest};

/// Max bytes per `Output` message when replaying from the ring buffer.
const OUTPUT_CHUNK: usize = 64 * 1024;
/// Outbound queue per connection (messages).
const OUT_QUEUE: usize = 1024;
/// A subscriber that lags further than this is resynced with a snapshot
/// instead of a replay (DESIGN.md §5.3).
const LAG_REPLAY_LIMIT: usize = 1024 * 1024;

/// Accept connections on `listener`. Peers with a different UID are refused.
pub async fn serve(listener: UnixListener, manager: Arc<SessionManager>) -> std::io::Result<()> {
    let my_uid = Uid::current().as_raw();
    let mut next_conn = 0u64;
    loop {
        let (stream, _) = listener.accept().await?;
        next_conn += 1;
        let conn_id = next_conn;
        match stream.peer_cred() {
            Ok(cred) if cred.uid() == my_uid => {}
            Ok(cred) => {
                tracing::warn!(
                    conn = conn_id,
                    uid = cred.uid(),
                    "refused connection from another user"
                );
                continue;
            }
            Err(e) => {
                tracing::warn!(conn = conn_id, error = %e, "cannot read peer credentials; refused");
                continue;
            }
        }
        let manager = Arc::clone(&manager);
        tokio::spawn(async move {
            tracing::info!(conn = conn_id, "connection opened");
            if let Err(e) = handle_connection(stream, manager).await {
                tracing::warn!(conn = conn_id, error = %e, "connection error");
            }
            tracing::info!(conn = conn_id, "connection closed");
        });
    }
}

/// Aborts the forwarding task and decrements the attach count when dropped.
struct Attachment {
    task: JoinHandle<()>,
    session: Arc<Session>,
}

impl Drop for Attachment {
    fn drop(&mut self) {
        self.task.abort();
        self.session.attach_count_dec();
    }
}

fn error(code: ErrorCode, message: impl Into<String>) -> ServerMsg {
    ServerMsg::Error {
        code,
        message: message.into(),
    }
}

/// Serve one client over any byte stream (Unix socket, test pipe).
pub async fn handle_connection<S>(stream: S, manager: Arc<SessionManager>) -> anyhow::Result<()>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let (mut reader, mut writer) = tokio::io::split(stream);
    let (out_tx, mut out_rx) = mpsc::channel::<ServerMsg>(OUT_QUEUE);

    let writer_task = tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            let bytes = match encode(&msg) {
                Ok(b) => b,
                Err(e) => {
                    tracing::error!(error = %e, "encode failed");
                    continue;
                }
            };
            if write_frame(&mut writer, &bytes).await.is_err() {
                break;
            }
        }
        let _ = writer.shutdown().await;
    });

    let mut conn = Connection {
        manager,
        out: out_tx,
        handshaken: false,
        attached: HashMap::new(),
    };

    let result = loop {
        let data = match read_frame(&mut reader).await {
            Ok(Some(d)) => d,
            Ok(None) => break Ok(()),
            // A peer that vanishes mid-frame (network loss) is not an error.
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => break Ok(()),
            Err(e) => break Err(e.into()),
        };
        let msg = match decode::<ClientMsg>(&data) {
            Ok(m) => m,
            Err(e) => {
                conn.send(error(ErrorCode::InvalidRequest, e.to_string()))
                    .await;
                continue;
            }
        };
        if !conn.handle(msg).await {
            break Ok(());
        }
    };

    drop(conn);
    let _ = writer_task.await;
    result
}

struct Connection {
    manager: Arc<SessionManager>,
    out: mpsc::Sender<ServerMsg>,
    handshaken: bool,
    attached: HashMap<SessionId, Attachment>,
}

impl Connection {
    async fn send(&self, msg: ServerMsg) {
        let _ = self.out.send(msg).await;
    }

    fn session(&self, id: &str) -> Result<Arc<Session>, ServerMsg> {
        self.manager
            .get(id)
            .ok_or_else(|| error(ErrorCode::SessionNotFound, format!("no session {id}")))
    }

    /// Returns `false` to close the connection.
    async fn handle(&mut self, msg: ClientMsg) -> bool {
        if !self.handshaken {
            return match msg {
                ClientMsg::Hello {
                    protocol_version,
                    client_name,
                } if protocol_version == PROTOCOL_VERSION => {
                    tracing::info!(%client_name, "handshake ok");
                    self.handshaken = true;
                    self.send(ServerMsg::HelloAck {
                        protocol_version: PROTOCOL_VERSION,
                        agent_version: env!("CARGO_PKG_VERSION").to_string(),
                    })
                    .await;
                    true
                }
                ClientMsg::Hello {
                    protocol_version, ..
                } => {
                    self.send(error(
                        ErrorCode::VersionMismatch,
                        format!("agent speaks {PROTOCOL_VERSION}, client {protocol_version}"),
                    ))
                    .await;
                    false
                }
                _ => {
                    self.send(error(ErrorCode::HandshakeRequired, "send Hello first"))
                        .await;
                    false
                }
            };
        }

        let reply = match msg {
            ClientMsg::Hello { .. } => Some(error(ErrorCode::InvalidRequest, "duplicate Hello")),
            ClientMsg::Ping { nonce } => Some(ServerMsg::Pong { nonce }),
            ClientMsg::ListSessions => Some(ServerMsg::SessionList {
                sessions: self.manager.list(),
            }),
            ClientMsg::CreateSession {
                name,
                cols,
                rows,
                command,
                env,
            } => {
                let req = SpawnRequest {
                    name,
                    cols,
                    rows,
                    command,
                    env,
                };
                Some(match self.manager.create(req) {
                    Ok(s) => ServerMsg::SessionCreated { session: s.info() },
                    Err(e @ crate::session::ManagerError::TooManySessions(_)) => {
                        error(ErrorCode::TooManySessions, e.to_string())
                    }
                    Err(e) => error(ErrorCode::SpawnFailed, e.to_string()),
                })
            }
            ClientMsg::Attach {
                session_id,
                last_offset,
                cols,
                rows,
            } => match self.session(&session_id) {
                Err(e) => Some(e),
                Ok(session) => {
                    self.attach(session, last_offset, cols, rows).await;
                    None
                }
            },
            ClientMsg::Detach { session_id } => {
                if self.attached.remove(&session_id).is_some() {
                    Some(ServerMsg::Detached { session_id })
                } else {
                    Some(error(ErrorCode::InvalidRequest, "not attached"))
                }
            }
            ClientMsg::Input { session_id, bytes } => match self.session(&session_id) {
                Err(e) => Some(e),
                Ok(s) if s.is_exited() => {
                    Some(error(ErrorCode::SessionExited, "session has exited"))
                }
                Ok(s) => {
                    if s.write_input(bytes).await {
                        None
                    } else {
                        Some(error(ErrorCode::SessionExited, "pty closed"))
                    }
                }
            },
            ClientMsg::Resize {
                session_id,
                cols,
                rows,
            } => match self.session(&session_id) {
                Err(e) => Some(e),
                Ok(s) => s
                    .resize(cols, rows)
                    .err()
                    .map(|e| error(ErrorCode::Internal, format!("resize: {e:#}"))),
            },
            ClientMsg::Ack { session_id, offset } => {
                tracing::trace!(%session_id, offset, "ack");
                None
            }
            ClientMsg::KillSession { session_id } => match self.session(&session_id) {
                Err(e) => Some(e),
                Ok(s) => {
                    self.attached.remove(&session_id);
                    if !s.is_exited()
                        && let Err(e) = s.kill()
                    {
                        tracing::warn!(session = %session_id, error = %e, "kill failed");
                    }
                    self.manager.remove(&session_id);
                    Some(ServerMsg::SessionKilled { session_id })
                }
            },
        };
        if let Some(reply) = reply {
            self.send(reply).await;
        }
        true
    }

    async fn attach(
        &mut self,
        session: Arc<Session>,
        last_offset: Option<u64>,
        cols: u16,
        rows: u16,
    ) {
        // Replace any existing attachment of this connection to the session.
        self.attached.remove(&session.id);
        if let Err(e) = session.resize(cols, rows) {
            tracing::warn!(session = %session.id, error = %e, "resize on attach failed");
        }
        let start = session.resume(last_offset, usize::MAX);
        let mode = match start.resume {
            Resume::Incremental { .. } => ResumeMode::Incremental,
            Resume::Snapshot(_) => ResumeMode::Snapshot,
        };
        self.send(ServerMsg::Attached {
            session_id: session.id.clone(),
            mode,
        })
        .await;

        session.attach_count_inc();
        let out = self.out.clone();
        let s = Arc::clone(&session);
        let task = tokio::spawn(async move {
            let next = start.resume.end_offset();
            send_resume(&out, &s.id, start.resume).await;
            if let Some(exit) = start.exited {
                let _ = out
                    .send(ServerMsg::SessionExited {
                        session_id: s.id.clone(),
                        exit_code: exit.exit_code,
                    })
                    .await;
                return;
            }
            forward(s, start.events, next, out).await;
        });
        self.attached
            .insert(session.id.clone(), Attachment { task, session });
    }
}

async fn send_resume(out: &mpsc::Sender<ServerMsg>, id: &SessionId, resume: Resume) {
    match resume {
        Resume::Incremental { offset, bytes } => {
            let mut off = offset;
            for chunk in bytes.chunks(OUTPUT_CHUNK) {
                let msg = ServerMsg::Output {
                    session_id: id.clone(),
                    offset: off,
                    bytes: chunk.to_vec(),
                };
                if out.send(msg).await.is_err() {
                    return;
                }
                off += chunk.len() as u64;
            }
        }
        Resume::Snapshot(snapshot) => {
            let _ = out
                .send(ServerMsg::Snapshot {
                    session_id: id.clone(),
                    snapshot,
                })
                .await;
        }
    }
}

/// Stream live events to the client. `next` is the offset the client has.
async fn forward(
    session: Arc<Session>,
    mut events: broadcast::Receiver<Event>,
    mut next: u64,
    out: mpsc::Sender<ServerMsg>,
) {
    loop {
        match events.recv().await {
            Ok(Event::Output { offset, bytes }) => {
                let end = offset + bytes.len() as u64;
                if end <= next {
                    continue;
                }
                if offset > next {
                    // Cannot happen with a consistent subscribe, but recover anyway.
                    tracing::warn!(session = %session.id, offset, next, "gap in output; resyncing");
                    let start = session.resume(Some(next), LAG_REPLAY_LIMIT);
                    next = start.resume.end_offset();
                    events = start.events;
                    send_resume(&out, &session.id, start.resume).await;
                    continue;
                }
                let skip = (next - offset) as usize;
                let msg = ServerMsg::Output {
                    session_id: session.id.clone(),
                    offset: next,
                    bytes: bytes[skip..].to_vec(),
                };
                if out.send(msg).await.is_err() {
                    return;
                }
                next = end;
            }
            Ok(Event::Exited { exit_code }) => {
                let _ = out
                    .send(ServerMsg::SessionExited {
                        session_id: session.id.clone(),
                        exit_code,
                    })
                    .await;
                return;
            }
            Err(broadcast::error::RecvError::Lagged(n)) => {
                tracing::debug!(session = %session.id, skipped = n, "subscriber lagged; resyncing");
                let start = session.resume(Some(next), LAG_REPLAY_LIMIT);
                next = start.resume.end_offset();
                events = start.events;
                send_resume(&out, &session.id, start.resume).await;
                if let Some(exit) = start.exited {
                    let _ = out
                        .send(ServerMsg::SessionExited {
                            session_id: session.id.clone(),
                            exit_code: exit.exit_code,
                        })
                        .await;
                    return;
                }
            }
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}
