//! Unix-socket server and per-connection protocol handling (DESIGN.md §6).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use bytes::Bytes;
use comlink_proto::frame::{read_frame, write_frame};
use comlink_proto::{ClientMsg, ErrorCode, PROTOCOL_VERSION, ServerMsg, SessionId, decode, encode};
use nix::unistd::Uid;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::UnixListener;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::session::{
    InputError, ManagerError, Resume, SessionHandle, SessionManager, SpawnRequest, SubEvent,
};

/// Max bytes per `Output` message when replaying from the ring buffer.
const OUTPUT_CHUNK: usize = 64 * 1024;
/// Outbound queue per connection (messages).
const OUT_QUEUE: usize = 1024;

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

/// Forwards one subscription to the connection; aborted when dropped.
struct Forwarder(JoinHandle<()>);

impl Drop for Forwarder {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn error(code: ErrorCode, message: impl Into<String>) -> ServerMsg {
    ServerMsg::Error {
        code,
        message: message.into(),
    }
}

fn gone() -> ServerMsg {
    error(ErrorCode::SessionNotFound, "session is gone")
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
        overflowed: HashSet::new(),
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

/// Per-connection state. Requests are handled in order; nothing here waits
/// on a session's program (input is queued without blocking, kills finish in
/// the background), so pings and other sessions are never held up.
struct Connection {
    manager: Arc<SessionManager>,
    out: mpsc::Sender<ServerMsg>,
    handshaken: bool,
    attached: HashMap<SessionId, Forwarder>,
    /// Sessions that rejected input; reported once until input is accepted
    /// again, so a flood does not produce a flood of errors.
    overflowed: HashSet<SessionId>,
}

impl Connection {
    async fn send(&self, msg: ServerMsg) {
        let _ = self.out.send(msg).await;
    }

    fn session(&self, id: &str) -> Result<SessionHandle, ServerMsg> {
        self.manager
            .get(id)
            .ok_or_else(|| error(ErrorCode::SessionNotFound, format!("no session {id}")))
    }

    /// Returns `false` to close the connection.
    async fn handle(&mut self, msg: ClientMsg) -> bool {
        if !self.handshaken {
            return self.handshake(msg).await;
        }
        let reply = match msg {
            ClientMsg::Hello { .. } => Some(error(ErrorCode::InvalidRequest, "duplicate Hello")),
            ClientMsg::Ping { nonce } => Some(ServerMsg::Pong { nonce }),
            ClientMsg::ListSessions => Some(ServerMsg::SessionList {
                sessions: self.manager.list().await,
            }),
            ClientMsg::CreateSession {
                name,
                cols,
                rows,
                command,
                env,
            } => Some(
                self.create(SpawnRequest {
                    name,
                    cols,
                    rows,
                    command,
                    env,
                })
                .await,
            ),
            ClientMsg::Attach {
                session_id,
                last_offset,
                cols,
                rows,
            } => match self.session(&session_id) {
                Err(e) => Some(e),
                Ok(s) => self.attach(s, last_offset, cols, rows).await,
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
                Ok(s) => match s.write_input(Bytes::from(bytes)) {
                    Ok(()) => {
                        self.overflowed.remove(&session_id);
                        None
                    }
                    Err(InputError::Full) => self
                        .overflowed
                        .insert(session_id)
                        .then(|| error(ErrorCode::InputOverflow, InputError::Full.to_string())),
                    Err(InputError::Closed) => {
                        Some(error(ErrorCode::SessionExited, "session has exited"))
                    }
                },
            },
            ClientMsg::Resize {
                session_id,
                cols,
                rows,
            } => match self.session(&session_id) {
                Err(e) => Some(e),
                Ok(s) => s.resize(cols, rows).await.err().map(|_| gone()),
            },
            ClientMsg::Ack { session_id, offset } => {
                tracing::trace!(%session_id, offset, "ack");
                None
            }
            ClientMsg::KillSession { session_id } => match self.session(&session_id) {
                Err(e) => Some(e),
                Ok(s) => {
                    self.attached.remove(&session_id);
                    self.kill(s);
                    None
                }
            },
        };
        if let Some(reply) = reply {
            self.send(reply).await;
        }
        true
    }

    async fn handshake(&mut self, msg: ClientMsg) -> bool {
        match msg {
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
        }
    }

    async fn create(&self, req: SpawnRequest) -> ServerMsg {
        let handle = match self.manager.create(req).await {
            Ok(h) => h,
            Err(e @ ManagerError::TooManySessions(_)) => {
                return error(ErrorCode::TooManySessions, e.to_string());
            }
            Err(e) => return error(ErrorCode::SpawnFailed, e.to_string()),
        };
        match handle.info().await {
            Ok(session) => ServerMsg::SessionCreated { session },
            Err(_) => gone(),
        }
    }

    /// Kill in the background: escalation can take seconds. The session stays
    /// listed until it has exited; `SessionKilled` is sent then.
    fn kill(&self, session: SessionHandle) {
        let manager = Arc::clone(&self.manager);
        let out = self.out.clone();
        tokio::spawn(async move {
            let id = session.id().clone();
            let _ = session.kill().await;
            if !session.is_exited() {
                tracing::warn!(session = %id, "processes survived SIGKILL; removing anyway");
            }
            manager.remove(&id);
            let _ = out.send(ServerMsg::SessionKilled { session_id: id }).await;
        });
    }

    async fn attach(
        &mut self,
        session: SessionHandle,
        last_offset: Option<u64>,
        cols: u16,
        rows: u16,
    ) -> Option<ServerMsg> {
        let id = session.id().clone();
        // Replace any existing attachment of this connection to the session.
        self.attached.remove(&id);
        let Ok(attachment) = session.attach(last_offset, cols, rows).await else {
            return Some(gone());
        };
        self.send(ServerMsg::Attached {
            session_id: id.clone(),
            mode: attachment.mode,
        })
        .await;
        let task = tokio::spawn(forward(id.clone(), attachment.events, self.out.clone()));
        self.attached.insert(id, Forwarder(task));
        None
    }
}

/// Relay a subscription to the client until the session exits or the
/// connection goes away.
async fn forward(
    id: SessionId,
    mut events: mpsc::Receiver<SubEvent>,
    out: mpsc::Sender<ServerMsg>,
) {
    while let Some(ev) = events.recv().await {
        let last = matches!(ev, SubEvent::Exited { .. });
        for msg in messages(&id, ev) {
            if out.send(msg).await.is_err() {
                return;
            }
        }
        if last {
            return;
        }
    }
}

/// Protocol messages for one subscription event.
fn messages(id: &SessionId, ev: SubEvent) -> Vec<ServerMsg> {
    let output = |offset: u64, bytes: &[u8]| ServerMsg::Output {
        session_id: id.clone(),
        offset,
        bytes: bytes.to_vec(),
    };
    match ev {
        SubEvent::Resume(Resume::Incremental { offset, bytes }) => bytes
            .chunks(OUTPUT_CHUNK)
            .scan(offset, |off, chunk| {
                let msg = output(*off, chunk);
                *off += chunk.len() as u64;
                Some(msg)
            })
            .collect(),
        SubEvent::Resume(Resume::Snapshot(snapshot)) => vec![ServerMsg::Snapshot {
            session_id: id.clone(),
            snapshot,
        }],
        SubEvent::Output { offset, bytes } => vec![output(offset, &bytes)],
        SubEvent::Exited { exit_code } => vec![ServerMsg::SessionExited {
            session_id: id.clone(),
            exit_code,
        }],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incremental_resume_is_chunked_contiguously() {
        let bytes = Bytes::from(vec![7u8; OUTPUT_CHUNK * 2 + 10]);
        let msgs = messages(
            &"1".to_string(),
            SubEvent::Resume(Resume::Incremental { offset: 100, bytes }),
        );
        let offsets: Vec<(u64, usize)> = msgs
            .iter()
            .map(|m| match m {
                ServerMsg::Output { offset, bytes, .. } => (*offset, bytes.len()),
                other => panic!("unexpected {other:?}"),
            })
            .collect();
        let c = OUTPUT_CHUNK as u64;
        assert_eq!(
            offsets,
            vec![
                (100, OUTPUT_CHUNK),
                (100 + c, OUTPUT_CHUNK),
                (100 + 2 * c, 10)
            ]
        );
    }

    #[test]
    fn empty_replay_sends_nothing() {
        let msgs = messages(
            &"1".to_string(),
            SubEvent::Resume(Resume::Incremental {
                offset: 5,
                bytes: Bytes::new(),
            }),
        );
        assert!(msgs.is_empty());
    }
}
