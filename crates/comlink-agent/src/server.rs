//! Unix-socket server and per-connection protocol handling (DESIGN.md §6).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use bytes::{Bytes, BytesMut};
use comlink_proto::frame::{MAX_FRAME, encode_frame, read_frame};
use comlink_proto::{
    ALL_FEATURES, ChannelId, ClientMsg, ErrorBody, ErrorCode, Limits, PROTOCOL_VERSION, Reply,
    Request, RequestId, ServerMsg, decode, normalize_name,
};
use nix::unistd::Uid;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, BufWriter};
use tokio::net::UnixListener;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::session::{
    INPUT_BUDGET, InputError, ManagerError, PaneHandle, Resume, SessionManager, SpawnRequest,
    SubEvent,
};

/// Max bytes per `Output` message when replaying from the ring buffer.
const OUTPUT_CHUNK: usize = 64 * 1024;
/// Max bytes per `Input` message.
pub const MAX_INPUT: usize = 64 * 1024;
/// Outbound queue per connection (messages).
const OUT_QUEUE: usize = 1024;
/// Read and write buffer of a client connection.
const IO_BUF: usize = 64 * 1024;

pub fn limits() -> Limits {
    Limits {
        max_frame: MAX_FRAME as u32,
        max_input: MAX_INPUT as u32,
        input_budget: INPUT_BUDGET as u32,
    }
}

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

/// An attachment of this connection to a pane.
struct Channel {
    pane: PaneHandle,
    _forwarder: Forwarder,
}

fn err(code: ErrorCode, message: impl Into<String>) -> ErrorBody {
    ErrorBody::new(code, message)
}

fn gone() -> ErrorBody {
    err(ErrorCode::PaneNotFound, "pane is gone")
}

fn manager_err(e: ManagerError) -> ErrorBody {
    let code = match &e {
        ManagerError::TooManyPanes(_) => ErrorCode::TooManyPanes,
        ManagerError::Spawn(_) => ErrorCode::SpawnFailed,
        ManagerError::SessionNotFound(_) => ErrorCode::SessionNotFound,
        ManagerError::PaneNotFound(_) => ErrorCode::PaneNotFound,
    };
    err(code, e.to_string())
}

/// Serve one client over any byte stream (Unix socket, test pipe).
pub async fn handle_connection<S>(stream: S, manager: Arc<SessionManager>) -> anyhow::Result<()>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let (reader, writer) = tokio::io::split(stream);
    let mut reader = BufReader::with_capacity(IO_BUF, reader);
    let mut writer = BufWriter::with_capacity(IO_BUF, writer);
    let (out_tx, mut out_rx) = mpsc::channel::<ServerMsg>(OUT_QUEUE);

    // Frames queued together are written together: flush only once the
    // queue is empty (#8).
    let writer_task = tokio::spawn(async move {
        'conn: while let Some(mut msg) = out_rx.recv().await {
            loop {
                match encode_frame(&msg) {
                    Ok(frame) => {
                        if writer.write_all(&frame).await.is_err() {
                            break 'conn;
                        }
                    }
                    Err(e) => tracing::error!(error = %e, "encode failed"),
                }
                match out_rx.try_recv() {
                    Ok(next) => msg = next,
                    Err(_) => break,
                }
            }
            if writer.flush().await.is_err() {
                break;
            }
        }
        let _ = writer.shutdown().await;
    });

    let mut conn = Connection {
        manager,
        out: out_tx,
        handshaken: false,
        features: Vec::new(),
        channels: HashMap::new(),
        next_ch: 1,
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
                conn.send(ServerMsg::Error(err(
                    ErrorCode::InvalidRequest,
                    e.to_string(),
                )))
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

/// Per-connection state. Messages are handled in order; nothing here waits
/// on a pane's program (input is queued without blocking, kills finish in
/// the background), so pings and other channels are never held up.
struct Connection {
    manager: Arc<SessionManager>,
    out: mpsc::Sender<ServerMsg>,
    handshaken: bool,
    /// Features enabled in the handshake.
    features: Vec<String>,
    channels: HashMap<ChannelId, Channel>,
    next_ch: ChannelId,
    /// Channels that rejected input; reported once until input is accepted
    /// again, so a flood does not produce a flood of errors.
    overflowed: HashSet<ChannelId>,
}

impl Connection {
    async fn send(&self, msg: ServerMsg) {
        let _ = self.out.send(msg).await;
    }

    fn channel(&self, ch: ChannelId) -> Result<&Channel, ErrorBody> {
        self.channels
            .get(&ch)
            .ok_or_else(|| err(ErrorCode::UnknownChannel, format!("no channel {ch}")))
    }

    /// Returns `false` to close the connection.
    async fn handle(&mut self, msg: ClientMsg) -> bool {
        if !self.handshaken {
            return self.handshake(msg).await;
        }
        let channel_error = match msg {
            ClientMsg::Hello { .. } => {
                self.send(ServerMsg::Error(err(
                    ErrorCode::InvalidRequest,
                    "duplicate Hello",
                )))
                .await;
                return true;
            }
            ClientMsg::Ping { nonce } => {
                self.send(ServerMsg::Pong { nonce }).await;
                return true;
            }
            ClientMsg::Request { id, body } => {
                self.request(id, body).await;
                return true;
            }
            ClientMsg::Input { ch, bytes } => self.input(ch, bytes).map_err(|e| (ch, e)),
            ClientMsg::Resize { ch, cols, rows } => match self.channel(ch) {
                Err(e) => Err((ch, e)),
                Ok(c) => c.pane.resize(cols, rows).await.map_err(|_| (ch, gone())),
            },
            ClientMsg::Ack { ch, offset } => {
                tracing::trace!(ch, offset, "ack");
                Ok(())
            }
        };
        if let Err((ch, error)) = channel_error {
            self.send(ServerMsg::ChannelError { ch, error }).await;
        }
        true
    }

    async fn handshake(&mut self, msg: ClientMsg) -> bool {
        match msg {
            ClientMsg::Hello {
                protocol_version,
                client_name,
                features,
            } if protocol_version == PROTOCOL_VERSION => {
                let enabled: Vec<String> = features
                    .into_iter()
                    .filter(|f| ALL_FEATURES.contains(&f.as_str()))
                    .collect();
                tracing::info!(%client_name, ?enabled, "handshake ok");
                self.handshaken = true;
                self.features = enabled.clone();
                self.send(ServerMsg::HelloAck {
                    protocol_version: PROTOCOL_VERSION,
                    agent_version: env!("CARGO_PKG_VERSION").to_string(),
                    features: enabled,
                    limits: limits(),
                })
                .await;
                true
            }
            ClientMsg::Hello {
                protocol_version, ..
            } => {
                self.send(ServerMsg::Error(err(
                    ErrorCode::VersionMismatch,
                    format!(
                        "agent {} speaks protocol {PROTOCOL_VERSION}, client {protocol_version}; \
                         update the older side (restart the daemon after upgrading the agent)",
                        env!("CARGO_PKG_VERSION")
                    ),
                )))
                .await;
                false
            }
            _ => {
                self.send(ServerMsg::Error(err(
                    ErrorCode::HandshakeRequired,
                    "send Hello first",
                )))
                .await;
                false
            }
        }
    }

    async fn request(&mut self, id: RequestId, body: Request) {
        // A client must not use a feature it did not negotiate: an older
        // agent could not decode the request.
        if let Some(f) = body.required_feature()
            && !self.features.iter().any(|x| x == f)
        {
            let result = Err(err(
                ErrorCode::InvalidRequest,
                format!("feature {f} was not enabled in Hello"),
            ));
            self.send(ServerMsg::Response { id, result }).await;
            return;
        }
        let result = match body {
            Request::ListSessions => Ok(Reply::SessionList {
                sessions: self.manager.list().await,
            }),
            Request::CreateSession {
                name,
                cols,
                rows,
                command,
                env,
            } => self
                .manager
                .create_session(SpawnRequest {
                    name,
                    cols,
                    rows,
                    command,
                    env,
                })
                .await
                .map(|session| Reply::SessionCreated { session })
                .map_err(manager_err),
            Request::CreateWindow {
                session_id,
                name,
                cols,
                rows,
                command,
                env,
            } => self
                .manager
                .create_window(
                    &session_id,
                    SpawnRequest {
                        name,
                        cols,
                        rows,
                        command,
                        env,
                    },
                )
                .await
                .map(|(session, pane_id)| Reply::PaneCreated { session, pane_id })
                .map_err(manager_err),
            Request::SplitPane {
                pane_id,
                direction,
                cols,
                rows,
                command,
                env,
            } => self
                .manager
                .split_pane(
                    &pane_id,
                    direction,
                    SpawnRequest {
                        name: None,
                        cols,
                        rows,
                        command,
                        env,
                    },
                )
                .await
                .map(|(session, pane_id)| Reply::PaneCreated { session, pane_id })
                .map_err(manager_err),
            Request::RenameSession { session_id, name } => {
                match self
                    .manager
                    .rename_session(&session_id, normalize_name(name.as_deref()))
                {
                    Err(e) => Err(manager_err(e)),
                    Ok(()) => match self.manager.session_info(&session_id).await {
                        Some(session) => Ok(Reply::SessionRenamed { session }),
                        None => Err(manager_err(ManagerError::SessionNotFound(session_id))),
                    },
                }
            }
            Request::PaneCommands { session_id } => self
                .manager
                .pane_commands(&session_id)
                .await
                .map(|panes| Reply::PaneCommands { panes })
                .map_err(manager_err),
            Request::SelectPane { pane_id } => self
                .manager
                .select_pane(&pane_id)
                .map(|()| Reply::PaneSelected)
                .map_err(manager_err),
            Request::Attach {
                session_id,
                pane_id,
                last_offset,
                cols,
                rows,
            } => match self.manager.pane(&session_id, pane_id.as_deref()) {
                Err(e) => Err(manager_err(e)),
                Ok(p) => {
                    self.attach(id, p, last_offset, cols, rows).await;
                    return;
                }
            },
            Request::Detach { ch } => {
                self.overflowed.remove(&ch);
                match self.channels.remove(&ch) {
                    Some(_) => Ok(Reply::Detached),
                    None => Err(err(ErrorCode::UnknownChannel, format!("no channel {ch}"))),
                }
            }
            Request::KillPane { pane_id } => {
                let manager = Arc::clone(&self.manager);
                self.in_background(id, async move {
                    manager
                        .kill_pane(&pane_id)
                        .await
                        .map(|()| Reply::PaneKilled)
                        .map_err(manager_err)
                });
                return;
            }
            Request::KillSession { session_id } => {
                let manager = Arc::clone(&self.manager);
                self.in_background(id, async move {
                    manager
                        .kill_session(&session_id)
                        .await
                        .map(|()| Reply::SessionKilled)
                        .map_err(manager_err)
                });
                return;
            }
        };
        self.send(ServerMsg::Response { id, result }).await;
    }

    fn input(&mut self, ch: ChannelId, bytes: Vec<u8>) -> Result<(), ErrorBody> {
        if bytes.len() > MAX_INPUT {
            return Err(err(
                ErrorCode::InvalidRequest,
                format!(
                    "input of {} bytes exceeds max_input {MAX_INPUT}",
                    bytes.len()
                ),
            ));
        }
        let pane = &self.channel(ch)?.pane;
        match pane.write_input(Bytes::from(bytes)) {
            Ok(()) => {
                self.overflowed.remove(&ch);
                Ok(())
            }
            Err(InputError::Full) if !self.overflowed.insert(ch) => Ok(()),
            Err(InputError::Full) => {
                Err(err(ErrorCode::InputOverflow, InputError::Full.to_string()))
            }
            Err(InputError::Closed) => Err(err(ErrorCode::SessionExited, "pane has exited")),
        }
    }

    /// Answer request `id` from a task: kills take seconds (escalation),
    /// and other messages must not wait for them. Panes stay listed until
    /// they have exited; channels attached to them receive `Exited` as
    /// usual.
    fn in_background(
        &self,
        id: RequestId,
        f: impl std::future::Future<Output = Result<Reply, ErrorBody>> + Send + 'static,
    ) {
        let out = self.out.clone();
        tokio::spawn(async move {
            let result = f.await;
            let _ = out.send(ServerMsg::Response { id, result }).await;
        });
    }

    /// Attach and answer request `id`. The response is queued before the
    /// forwarder starts, so it precedes the channel's first message.
    async fn attach(
        &mut self,
        id: RequestId,
        pane: PaneHandle,
        last_offset: Option<u64>,
        cols: u16,
        rows: u16,
    ) {
        let Ok(attachment) = pane.attach(last_offset, cols, rows).await else {
            self.send(ServerMsg::Response {
                id,
                result: Err(gone()),
            })
            .await;
            return;
        };
        let ch = self.next_ch;
        self.next_ch = self.next_ch.checked_add(1).unwrap_or(1);
        self.send(ServerMsg::Response {
            id,
            result: Ok(Reply::Attached {
                ch,
                pane_id: pane.id().clone(),
                mode: attachment.mode,
            }),
        })
        .await;
        let task = tokio::spawn(forward(ch, attachment.events, self.out.clone()));
        self.channels.insert(
            ch,
            Channel {
                pane,
                _forwarder: Forwarder(task),
            },
        );
    }
}

/// Relay a subscription to the client until the pane exits or the
/// connection goes away.
async fn forward(
    ch: ChannelId,
    mut events: mpsc::Receiver<SubEvent>,
    out: mpsc::Sender<ServerMsg>,
) {
    let mut held = None;
    loop {
        let ev = match held.take() {
            Some(ev) => ev,
            None => match events.recv().await {
                Some(ev) => ev,
                None => return,
            },
        };
        let (ev, next) = coalesce(ev, || events.try_recv().ok());
        held = next;
        let last = matches!(ev, SubEvent::Exited { .. });
        for msg in messages(ch, ev) {
            if out.send(msg).await.is_err() {
                return;
            }
        }
        if last {
            return;
        }
    }
}

/// Merge output chunks that are already queued behind `first` into one, up
/// to [`OUTPUT_CHUNK`] bytes, so that a client that fell behind receives
/// fewer, larger messages (#9). Nothing waits for more output: an idle
/// queue sends the chunk as it is. Returns the merged event and the first
/// queued event that could not be merged.
fn coalesce(
    first: SubEvent,
    mut try_next: impl FnMut() -> Option<SubEvent>,
) -> (SubEvent, Option<SubEvent>) {
    let SubEvent::Output { offset, bytes } = first else {
        return (first, None);
    };
    let mut merged: Option<BytesMut> = None;
    let mut len = bytes.len();
    let mut held = None;
    while len < OUTPUT_CHUNK {
        let Some(ev) = try_next() else { break };
        match &ev {
            SubEvent::Output {
                offset: o,
                bytes: b,
            } if *o == offset + len as u64 && len + b.len() <= OUTPUT_CHUNK => {
                merged
                    .get_or_insert_with(|| {
                        let mut m = BytesMut::with_capacity(OUTPUT_CHUNK);
                        m.extend_from_slice(&bytes);
                        m
                    })
                    .extend_from_slice(b);
                len += b.len();
            }
            _ => {
                held = Some(ev);
                break;
            }
        }
    }
    let bytes = merged.map_or(bytes, BytesMut::freeze);
    (SubEvent::Output { offset, bytes }, held)
}

/// Protocol messages for one subscription event.
fn messages(ch: ChannelId, ev: SubEvent) -> Vec<ServerMsg> {
    let output = |offset: u64, bytes: Bytes| ServerMsg::Output { ch, offset, bytes };
    match ev {
        SubEvent::Resume(Resume::Incremental { offset, bytes }) => (0..bytes.len())
            .step_by(OUTPUT_CHUNK)
            .map(|start| {
                let end = (start + OUTPUT_CHUNK).min(bytes.len());
                output(offset + start as u64, bytes.slice(start..end))
            })
            .collect(),
        SubEvent::Resume(Resume::Snapshot(snapshot)) => vec![ServerMsg::Snapshot { ch, snapshot }],
        SubEvent::Output { offset, bytes } => vec![output(offset, bytes)],
        SubEvent::Exited { exit_code } => vec![ServerMsg::Exited { ch, exit_code }],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incremental_resume_is_chunked_contiguously() {
        let bytes = Bytes::from(vec![7u8; OUTPUT_CHUNK * 2 + 10]);
        let msgs = messages(
            1,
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

    fn out(offset: u64, bytes: &[u8]) -> SubEvent {
        SubEvent::Output {
            offset,
            bytes: Bytes::copy_from_slice(bytes),
        }
    }

    fn output_of(ev: &SubEvent) -> (u64, &[u8]) {
        match ev {
            SubEvent::Output { offset, bytes } => (*offset, bytes),
            _ => panic!("not output"),
        }
    }

    #[test]
    fn queued_contiguous_output_is_merged() {
        let mut queue = vec![out(14, b"!"), out(10, b"def"), out(7, b"abc")];
        let (ev, held) = coalesce(out(4, b"xyz"), || queue.pop());
        assert_eq!(output_of(&ev), (4, &b"xyzabcdef"[..]));
        // A gap stops merging; the event is kept for the next round.
        assert_eq!(output_of(&held.unwrap()), (14, &b"!"[..]));
        assert!(queue.is_empty());
    }

    #[test]
    fn merging_stops_at_chunk_size_and_at_other_events() {
        // Full: nothing more is read.
        let big = vec![1u8; OUTPUT_CHUNK - 2];
        let mut queue = vec![out(OUTPUT_CHUNK as u64, b"zz"), out(2, &big)];
        let (ev, held) = coalesce(out(0, b"ab"), || queue.pop());
        assert_eq!(output_of(&ev).1.len(), OUTPUT_CHUNK);
        assert!(held.is_none());
        assert_eq!(queue.len(), 1);
        // The next chunk would not fit: it is held.
        let big = vec![1u8; OUTPUT_CHUNK - 3];
        let mut queue = vec![out(OUTPUT_CHUNK as u64 - 1, b"zz"), out(2, &big)];
        let (ev, held) = coalesce(out(0, b"ab"), || queue.pop());
        assert_eq!(output_of(&ev).1.len(), OUTPUT_CHUNK - 1);
        assert_eq!(output_of(&held.unwrap()).0, OUTPUT_CHUNK as u64 - 1);

        let mut queue = vec![SubEvent::Exited { exit_code: Some(0) }];
        let (ev, held) = coalesce(out(0, b"ab"), || queue.pop());
        assert_eq!(output_of(&ev), (0, &b"ab"[..]));
        assert!(matches!(held, Some(SubEvent::Exited { .. })));

        let (ev, held) = coalesce(SubEvent::Exited { exit_code: None }, || {
            panic!("must not read ahead")
        });
        assert!(matches!(ev, SubEvent::Exited { .. }) && held.is_none());
    }

    /// Handshake with `features` over an in-memory stream, send one
    /// request and return its result.
    async fn request_with(features: &[&str], body: Request) -> Result<Reply, ErrorBody> {
        use crate::session::SessionConfig;
        let manager = Arc::new(SessionManager::new(SessionConfig {
            shell: "/bin/sh".into(),
            scrollback_bytes: 1 << 16,
            snapshot_scrollback_lines: 10,
            max_panes: 4,
        }));
        let (client, server) = tokio::io::duplex(1 << 16);
        tokio::spawn(handle_connection(server, manager));
        let (mut r, mut w) = tokio::io::split(client);
        let mut recv = async || -> ServerMsg {
            let frame = read_frame(&mut r).await.unwrap().unwrap();
            decode(&frame).unwrap()
        };
        let hello = ClientMsg::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_name: "test".into(),
            features: features.iter().map(|f| f.to_string()).collect(),
        };
        w.write_all(&encode_frame(&hello).unwrap()).await.unwrap();
        assert!(matches!(recv().await, ServerMsg::HelloAck { .. }));
        let req = ClientMsg::Request { id: 7, body };
        w.write_all(&encode_frame(&req).unwrap()).await.unwrap();
        match recv().await {
            ServerMsg::Response { id: 7, result } => result,
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn requests_need_their_feature() {
        let rename = || Request::RenameSession {
            session_id: "nope".into(),
            name: None,
        };
        let e = request_with(&[], rename()).await.unwrap_err();
        assert_eq!(e.code, ErrorCode::InvalidRequest, "{e}");
        // Negotiated: the request reaches the session manager.
        let e = request_with(ALL_FEATURES, rename()).await.unwrap_err();
        assert_eq!(e.code, ErrorCode::SessionNotFound, "{e}");
        // Requests without a feature work without negotiation.
        assert!(matches!(
            request_with(&[], Request::ListSessions).await,
            Ok(Reply::SessionList { .. })
        ));
    }

    #[test]
    fn every_feature_is_required_by_some_request() {
        let requests = [
            Request::RenameSession {
                session_id: String::new(),
                name: None,
            },
            Request::PaneCommands {
                session_id: String::new(),
            },
        ];
        for f in ALL_FEATURES {
            assert!(
                requests.iter().any(|r| r.required_feature() == Some(f)),
                "{f} is not required by any request"
            );
        }
    }

    #[test]
    fn empty_replay_sends_nothing() {
        let msgs = messages(
            1,
            SubEvent::Resume(Resume::Incremental {
                offset: 5,
                bytes: Bytes::new(),
            }),
        );
        assert!(msgs.is_empty());
    }
}
