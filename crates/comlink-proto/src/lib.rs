//! Wire protocol shared by `comlink-agent` and clients.
//!
//! Every WebSocket binary frame carries exactly one message encoded with
//! [`postcard`]. See `DESIGN.md` §6.

use serde::{Deserialize, Serialize};

#[cfg(feature = "io")]
pub mod frame;
pub mod paths;

/// Protocol version. Bumped on any incompatible change to the messages below.
pub const PROTOCOL_VERSION: u32 = 1;

/// Opaque session identifier assigned by the agent.
pub type SessionId = String;

/// Messages sent from a client to the agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClientMsg {
    /// First message on every connection.
    Hello {
        protocol_version: u32,
        client_name: String,
    },
    ListSessions,
    CreateSession {
        name: Option<String>,
        cols: u16,
        rows: u16,
        /// Program and arguments. `None` runs the agent's default shell.
        command: Option<Vec<String>>,
        env: Vec<(String, String)>,
    },
    /// Attach to a session, resuming after `last_offset` if given.
    Attach {
        session_id: SessionId,
        last_offset: Option<u64>,
        cols: u16,
        rows: u16,
    },
    Detach {
        session_id: SessionId,
    },
    Input {
        session_id: SessionId,
        bytes: Vec<u8>,
    },
    Resize {
        session_id: SessionId,
        cols: u16,
        rows: u16,
    },
    /// The client has processed output up to (excluding) `offset`.
    Ack {
        session_id: SessionId,
        offset: u64,
    },
    /// Terminate a running session, or remove an exited one from the list.
    KillSession {
        session_id: SessionId,
    },
    Ping {
        nonce: u64,
    },
}

/// Messages sent from the agent to a client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServerMsg {
    HelloAck {
        protocol_version: u32,
        agent_version: String,
    },
    SessionList {
        sessions: Vec<SessionInfo>,
    },
    SessionCreated {
        session: SessionInfo,
    },
    /// Reply to `Attach`. Followed by either `Output` (incremental) or
    /// `Snapshot` and then live `Output`.
    Attached {
        session_id: SessionId,
        mode: ResumeMode,
    },
    Detached {
        session_id: SessionId,
    },
    /// Full terminal state. See [`Snapshot`].
    Snapshot {
        session_id: SessionId,
        snapshot: Snapshot,
    },
    /// PTY output. `offset` is the session offset of `bytes[0]`.
    Output {
        session_id: SessionId,
        offset: u64,
        bytes: Vec<u8>,
    },
    SessionExited {
        session_id: SessionId,
        exit_code: Option<u32>,
    },
    SessionKilled {
        session_id: SessionId,
    },
    Pong {
        nonce: u64,
    },
    Error {
        code: ErrorCode,
        message: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ResumeMode {
    /// Missing bytes are replayed from the ring buffer.
    Incremental,
    /// A [`Snapshot`] follows; the client must reset its terminal state.
    Snapshot,
}

/// Terminal state at a given output offset.
///
/// `data` is a stream of terminal escape sequences that, written to a freshly
/// reset terminal of size `cols` x `rows`, reproduces the recent scrollback,
/// the visible screen, the cursor and the input modes. Live `Output` continues
/// from `offset`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub offset: u64,
    pub cols: u16,
    pub rows: u16,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub id: SessionId,
    pub name: Option<String>,
    /// Unix time in seconds.
    pub created_at: u64,
    /// Unix time in seconds of the last input or output.
    pub last_active: u64,
    pub cols: u16,
    pub rows: u16,
    pub attached_clients: u32,
    /// `Some` once the session's process has exited.
    pub exited: Option<ExitInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExitInfo {
    pub exit_code: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ErrorCode {
    VersionMismatch,
    HandshakeRequired,
    SessionNotFound,
    SessionExited,
    TooManySessions,
    SpawnFailed,
    InvalidRequest,
    Internal,
    /// Input was discarded: the program has not read earlier input yet.
    InputOverflow,
}

#[derive(Debug, thiserror::Error)]
pub enum CodecError {
    #[error("encode/decode failed: {0}")]
    Postcard(#[from] postcard::Error),
}

pub fn encode<T: Serialize>(msg: &T) -> Result<Vec<u8>, CodecError> {
    Ok(postcard::to_stdvec(msg)?)
}

pub fn decode<'a, T: Deserialize<'a>>(bytes: &'a [u8]) -> Result<T, CodecError> {
    Ok(postcard::from_bytes(bytes)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip_client(msg: ClientMsg) {
        let bytes = encode(&msg).unwrap();
        assert_eq!(decode::<ClientMsg>(&bytes).unwrap(), msg);
    }

    fn roundtrip_server(msg: ServerMsg) {
        let bytes = encode(&msg).unwrap();
        assert_eq!(decode::<ServerMsg>(&bytes).unwrap(), msg);
    }

    #[test]
    fn client_messages_roundtrip() {
        roundtrip_client(ClientMsg::Hello {
            protocol_version: PROTOCOL_VERSION,
            client_name: "test".into(),
        });
        roundtrip_client(ClientMsg::CreateSession {
            name: Some("main".into()),
            cols: 80,
            rows: 24,
            command: Some(vec!["/bin/sh".into(), "-l".into()]),
            env: vec![("TERM".into(), "xterm-256color".into())],
        });
        roundtrip_client(ClientMsg::Attach {
            session_id: "1".into(),
            last_offset: Some(u64::MAX),
            cols: 1,
            rows: 1,
        });
        roundtrip_client(ClientMsg::Input {
            session_id: "1".into(),
            bytes: vec![0, 1, 2, 255],
        });
        roundtrip_client(ClientMsg::Ping { nonce: 42 });
    }

    #[test]
    fn server_messages_roundtrip() {
        roundtrip_server(ServerMsg::Snapshot {
            session_id: "1".into(),
            snapshot: Snapshot {
                offset: 10,
                cols: 80,
                rows: 24,
                data: b"\x1b[H\x1b[Jhello".to_vec(),
            },
        });
        roundtrip_server(ServerMsg::SessionList {
            sessions: vec![SessionInfo {
                id: "1".into(),
                name: None,
                created_at: 1,
                last_active: 2,
                cols: 80,
                rows: 24,
                attached_clients: 0,
                exited: Some(ExitInfo { exit_code: Some(0) }),
            }],
        });
        roundtrip_server(ServerMsg::Error {
            code: ErrorCode::SessionNotFound,
            message: "nope".into(),
        });
    }

    #[test]
    fn garbage_is_rejected() {
        assert!(decode::<ClientMsg>(&[0xff, 0xff, 0xff]).is_err());
    }
}
