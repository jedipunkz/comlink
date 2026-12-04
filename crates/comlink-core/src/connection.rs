use comlink_proto::{ClientMsg, ErrorCode, PROTOCOL_VERSION, ServerMsg, decode, encode};
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("websocket: {0}")]
    WebSocket(#[from] tokio_tungstenite::tungstenite::Error),
    #[error("codec: {0}")]
    Codec(#[from] comlink_proto::CodecError),
    #[error("agent error {code:?}: {message}")]
    Agent { code: ErrorCode, message: String },
    #[error("unexpected message: {0:?}")]
    Unexpected(Box<ServerMsg>),
    #[error("connection closed")]
    Closed,
    #[error("timed out")]
    Timeout,
    #[error("output gap: have offset {have}, got output at {got}")]
    OutputGap { have: u64, got: u64 },
}

/// A handshaken connection to an agent.
pub struct Connection {
    tx: ConnSender,
    rx: ConnReceiver,
    agent_version: String,
}

pub struct ConnSender(SplitSink<Ws, Message>);
pub struct ConnReceiver(SplitStream<Ws>);

impl ConnSender {
    pub async fn send(&mut self, msg: &ClientMsg) -> Result<(), Error> {
        self.0.send(Message::Binary(encode(msg)?.into())).await?;
        Ok(())
    }

    pub async fn close(&mut self) {
        let _ = self.0.close().await;
    }
}

impl ConnReceiver {
    /// Next agent message. `Err(Closed)` when the connection ends.
    pub async fn recv(&mut self) -> Result<ServerMsg, Error> {
        loop {
            match self.0.next().await {
                None => return Err(Error::Closed),
                Some(frame) => match frame? {
                    Message::Binary(b) => return Ok(decode(&b)?),
                    Message::Close(_) => return Err(Error::Closed),
                    _ => continue,
                },
            }
        }
    }
}

impl Connection {
    /// Connect to `url` (e.g. `ws://127.0.0.1:7443`) and perform the handshake.
    pub async fn connect(url: &str, client_name: &str) -> Result<Self, Error> {
        let (ws, _) = tokio_tungstenite::connect_async(url).await?;
        if let MaybeTlsStream::Plain(s) = ws.get_ref() {
            let _ = s.set_nodelay(true);
        }
        let (sink, stream) = ws.split();
        let mut tx = ConnSender(sink);
        let mut rx = ConnReceiver(stream);
        tx.send(&ClientMsg::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_name: client_name.to_string(),
        })
        .await?;
        match rx.recv().await? {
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

    /// Send a close frame and end the connection.
    pub async fn close(mut self) {
        self.tx.close().await;
    }

    pub fn split(self) -> (ConnSender, ConnReceiver) {
        (self.tx, self.rx)
    }
}
