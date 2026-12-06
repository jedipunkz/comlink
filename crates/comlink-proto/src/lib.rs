//! Wire protocol shared by `comlink-agent` and clients.
//!
//! Every length-prefixed frame carries exactly one message encoded with
//! [`postcard`]. See `DESIGN.md` §6.

pub use bytes::Bytes;
use serde::{Deserialize, Serialize};

#[cfg(feature = "io")]
pub mod frame;
pub mod paths;

/// Protocol version. Bumped on any incompatible change to the messages below.
///
/// Version 2 adds request ids, per-connection channel handles and
/// capability negotiation (DESIGN.md §6.3). Version 3 adds windows and
/// panes.
pub const PROTOCOL_VERSION: u32 = 3;

/// Largest terminal size the agent and clients accept. The terminal models
/// allocate every cell up front, so a client-supplied size must be bounded
/// (#37). Larger requests are clamped, not rejected.
pub const MAX_COLS: u16 = 1000;
pub const MAX_ROWS: u16 = 500;

/// `(cols, rows)` clamped to `1..=MAX_COLS` and `1..=MAX_ROWS`.
pub fn clamp_size(cols: u16, rows: u16) -> (u16, u16) {
    (cols.clamp(1, MAX_COLS), rows.clamp(1, MAX_ROWS))
}

/// Feature (see [`ClientMsg::Hello`]) for [`Request::RenameSession`]. A
/// client sends that request only to agents that enabled the feature;
/// older agents cannot decode it.
pub const FEATURE_RENAME_SESSION: &str = "rename_session";

/// Feature for [`Request::PaneCommands`]. A client sends that request only
/// to agents that enabled the feature; older agents cannot decode it.
pub const FEATURE_PANE_COMMANDS: &str = "pane_commands";

/// Every feature this version implements. Agents enable these, clients
/// ask for them; [`Request::required_feature`] says which request needs
/// which.
pub const ALL_FEATURES: &[&str] = &[FEATURE_RENAME_SESSION, FEATURE_PANE_COMMANDS];

/// Longest program name the agent reports in [`PaneCommand`], in characters.
pub const MAX_COMMAND_CHARS: usize = 32;

/// Longest session name the agent keeps, in characters.
pub const MAX_NAME_CHARS: usize = 64;

/// A session name as stored: control characters (which could inject
/// escape sequences where names are printed) removed, trimmed, at most
/// [`MAX_NAME_CHARS`] characters. Blank → `None`.
pub fn normalize_name(name: Option<&str>) -> Option<String> {
    let clean: String = name?.chars().filter(|c| !c.is_control()).collect();
    let name: String = clean.trim().chars().take(MAX_NAME_CHARS).collect();
    let name = name.trim_end();
    (!name.is_empty()).then(|| name.to_string())
}

/// Opaque session identifier assigned by the agent.
pub type SessionId = String;

/// Window identifier, unique within the agent.
pub type WindowId = String;

/// Pane identifier, unique within the agent. A pane is one PTY.
pub type PaneId = String;

/// Request id chosen by the client; echoed in the matching [`ServerMsg::Response`].
pub type RequestId = u32;

/// Handle of one attachment, assigned by the agent in [`Reply::Attached`].
/// Scoped to the connection.
pub type ChannelId = u32;

/// Messages sent from a client to the agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClientMsg {
    /// First message on every connection.
    Hello {
        protocol_version: u32,
        client_name: String,
        /// Optional message families the client understands. The agent
        /// sends messages of a family only if both sides list it.
        features: Vec<String>,
    },
    /// A request answered by exactly one [`ServerMsg::Response`] with the same id.
    Request {
        id: RequestId,
        body: Request,
    },
    /// Keystrokes / paste for an attached channel. At most
    /// [`Limits::max_input`] bytes per message.
    Input {
        ch: ChannelId,
        bytes: Vec<u8>,
    },
    Resize {
        ch: ChannelId,
        cols: u16,
        rows: u16,
    },
    /// The client has processed output up to (excluding) `offset`.
    Ack {
        ch: ChannelId,
        offset: u64,
    },
    Ping {
        nonce: u64,
    },
}

/// Request bodies. See [`Reply`] for the successful answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Request {
    /// → [`Reply::SessionList`]
    ListSessions,
    /// → [`Reply::SessionCreated`]
    CreateSession {
        name: Option<String>,
        cols: u16,
        rows: u16,
        /// Program and arguments. `None` runs the agent's default shell.
        command: Option<Vec<String>>,
        env: Vec<(String, String)>,
    },
    /// Add a window with one pane to a session.
    /// → [`Reply::PaneCreated`]
    CreateWindow {
        session_id: SessionId,
        name: Option<String>,
        cols: u16,
        rows: u16,
        command: Option<Vec<String>>,
        env: Vec<(String, String)>,
    },
    /// Split a pane; the new pane goes right of or below it.
    /// → [`Reply::PaneCreated`]
    SplitPane {
        pane_id: PaneId,
        direction: SplitDirection,
        cols: u16,
        rows: u16,
        command: Option<Vec<String>>,
        env: Vec<(String, String)>,
    },
    /// Make a pane and its window the active ones of their session.
    /// → [`Reply::PaneSelected`]
    SelectPane { pane_id: PaneId },
    /// Attach to a pane (`None`: the session's active pane), resuming
    /// after `last_offset` if given.
    /// → [`Reply::Attached`], followed on the new channel by `Output`
    /// (incremental) or `Snapshot`, then live `Output`.
    Attach {
        session_id: SessionId,
        pane_id: Option<PaneId>,
        last_offset: Option<u64>,
        cols: u16,
        rows: u16,
    },
    /// → [`Reply::Detached`]
    Detach { ch: ChannelId },
    /// Terminate a pane's processes and remove it. Removing the last pane
    /// of a window removes the window, and the last window the session.
    /// → [`Reply::PaneKilled`] once the pane has exited.
    KillPane { pane_id: PaneId },
    /// Terminate every pane of a session, or remove an exited one.
    /// → [`Reply::SessionKilled`] once all panes have exited.
    KillSession { session_id: SessionId },
    /// Set a session's name (`None` or blank: remove it). The agent stores
    /// [`normalize_name`] of it. Only if [`FEATURE_RENAME_SESSION`] is
    /// enabled on the connection.
    /// → [`Reply::SessionRenamed`]
    RenameSession {
        session_id: SessionId,
        name: Option<String>,
    },
    /// The program running in the foreground of each pane of a session.
    /// Only if [`FEATURE_PANE_COMMANDS`] is enabled on the connection.
    /// → [`Reply::PaneCommands`]
    PaneCommands { session_id: SessionId },
}

impl Request {
    /// The feature that must be enabled on the connection for this request
    /// (older agents cannot decode it), if any.
    pub fn required_feature(&self) -> Option<&'static str> {
        match self {
            Request::RenameSession { .. } => Some(FEATURE_RENAME_SESSION),
            Request::PaneCommands { .. } => Some(FEATURE_PANE_COMMANDS),
            Request::ListSessions
            | Request::CreateSession { .. }
            | Request::CreateWindow { .. }
            | Request::SplitPane { .. }
            | Request::SelectPane { .. }
            | Request::Attach { .. }
            | Request::Detach { .. }
            | Request::KillPane { .. }
            | Request::KillSession { .. } => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reply {
    SessionList {
        sessions: Vec<SessionInfo>,
    },
    SessionCreated {
        session: SessionInfo,
    },
    /// The session after the change, and the new pane.
    PaneCreated {
        session: SessionInfo,
        pane_id: PaneId,
    },
    PaneSelected,
    Attached {
        ch: ChannelId,
        pane_id: PaneId,
        mode: ResumeMode,
    },
    Detached,
    PaneKilled,
    SessionKilled,
    /// The session after the change.
    SessionRenamed {
        session: SessionInfo,
    },
    PaneCommands {
        panes: Vec<PaneCommand>,
    },
}

/// The foreground program of a pane, as reported by
/// [`Reply::PaneCommands`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneCommand {
    pub pane_id: PaneId,
    /// Program name (no path, no arguments; control characters removed, at
    /// most [`MAX_COMMAND_CHARS`] characters). `None` if the pane has
    /// exited or the platform does not tell.
    pub command: Option<String>,
}

/// Messages sent from the agent to a client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServerMsg {
    HelloAck {
        protocol_version: u32,
        agent_version: String,
        /// Features enabled on this connection (subset of the client's).
        features: Vec<String>,
        limits: Limits,
    },
    Response {
        id: RequestId,
        result: Result<Reply, ErrorBody>,
    },
    /// Full terminal state for a channel. See [`Snapshot`]. May arrive at
    /// any time (resync after lag); the client resets its terminal.
    Snapshot {
        ch: ChannelId,
        snapshot: Snapshot,
    },
    /// PTY output. `offset` is the session offset of `bytes[0]`.
    ///
    /// `Bytes` lets the agent send slices of its output buffers without
    /// copying them; on the wire it is the same as `Vec<u8>`.
    Output {
        ch: ChannelId,
        offset: u64,
        bytes: Bytes,
    },
    /// The pane's process exited. Last message of the channel.
    Exited {
        ch: ChannelId,
        exit_code: Option<u32>,
    },
    /// A stream message (`Input`, `Resize`, `Ack`) for `ch` failed. The
    /// channel stays open unless `code` is `SessionExited` or
    /// `UnknownChannel`.
    ChannelError {
        ch: ChannelId,
        error: ErrorBody,
    },
    Pong {
        nonce: u64,
    },
    /// Connection-level error (handshake, undecodable message). The agent
    /// may close the connection after it.
    Error(ErrorBody),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorBody {
    pub code: ErrorCode,
    pub message: String,
}

impl ErrorBody {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for ErrorBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}: {}", self.code, self.message)
    }
}

/// Limits the agent enforces, announced in [`ServerMsg::HelloAck`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limits {
    /// Maximum encoded message size in bytes.
    pub max_frame: u32,
    /// Maximum `bytes` in one `Input`; clients split larger input.
    pub max_input: u32,
    /// Input bytes a session accepts before its program has read them;
    /// beyond that `Input` fails with `InputOverflow`.
    pub input_budget: u32,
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
    /// Unix time in seconds of the last input or output in any pane.
    pub last_active: u64,
    /// Size of the active pane.
    pub cols: u16,
    pub rows: u16,
    /// Clients attached to any pane.
    pub attached_clients: u32,
    /// `Some` once every pane has exited; the exit of the last one.
    pub exited: Option<ExitInfo>,
    pub windows: Vec<WindowInfo>,
    pub panes: Vec<PaneInfo>,
    pub active_window: WindowId,
}

impl SessionInfo {
    pub fn window(&self, id: &str) -> Option<&WindowInfo> {
        self.windows.iter().find(|w| w.id == id)
    }

    pub fn pane(&self, id: &str) -> Option<&PaneInfo> {
        self.panes.iter().find(|p| p.id == id)
    }

    /// The pane a client gets when it attaches without naming one.
    pub fn active_pane(&self) -> Option<&PaneId> {
        self.window(&self.active_window).map(|w| &w.active_pane)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowInfo {
    pub id: WindowId,
    pub name: Option<String>,
    pub layout: Layout,
    pub active_pane: PaneId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaneInfo {
    pub id: PaneId,
    pub window_id: WindowId,
    pub cols: u16,
    pub rows: u16,
    pub attached_clients: u32,
    /// Unix time in seconds of the last input or output.
    pub last_active: u64,
    /// `Some` once the pane's process has exited.
    pub exited: Option<ExitInfo>,
}

/// Where a new pane goes relative to the one that is split.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SplitDirection {
    /// Side by side; the new pane on the right.
    Right,
    /// Stacked; the new pane below.
    Down,
}

/// Arrangement of a window's panes. Children of a split share its space
/// equally.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Layout {
    Pane(PaneId),
    Split {
        direction: SplitDirection,
        children: Vec<Layout>,
    },
}

impl Layout {
    /// Pane IDs in reading order.
    pub fn panes(&self) -> Vec<&PaneId> {
        match self {
            Layout::Pane(id) => vec![id],
            Layout::Split { children, .. } => children.iter().flat_map(Layout::panes).collect(),
        }
    }

    /// Put `new` next to `target` in `direction`. Joins the enclosing split
    /// if it has the same direction. Returns `false` if `target` is not in
    /// the layout.
    pub fn split(&mut self, target: &str, direction: SplitDirection, new: PaneId) -> bool {
        match self {
            Layout::Pane(id) if id == target => {
                let old = std::mem::replace(self, Layout::Pane(String::new()));
                *self = Layout::Split {
                    direction,
                    children: vec![old, Layout::Pane(new)],
                };
                true
            }
            Layout::Pane(_) => false,
            Layout::Split {
                direction: d,
                children,
            } => {
                let same = *d == direction;
                for i in 0..children.len() {
                    if same && matches!(&children[i], Layout::Pane(id) if id == target) {
                        children.insert(i + 1, Layout::Pane(new));
                        return true;
                    }
                    if children[i].split(target, direction, new.clone()) {
                        return true;
                    }
                }
                false
            }
        }
    }

    /// Remove pane `target`. A split left with one child is replaced by
    /// that child. Returns `false` if the layout is now empty (it was only
    /// `target`).
    pub fn remove(&mut self, target: &str) -> bool {
        match self {
            Layout::Pane(id) => id != target,
            Layout::Split { children, .. } => {
                children.retain_mut(|c| c.remove(target));
                match children.len() {
                    0 => false,
                    1 => {
                        *self = children.pop().expect("one child");
                        true
                    }
                    _ => true,
                }
            }
        }
    }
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
    PaneNotFound,
    SessionExited,
    TooManyPanes,
    SpawnFailed,
    InvalidRequest,
    Internal,
    /// Input was discarded: the program has not read earlier input yet.
    InputOverflow,
    /// No such channel on this connection.
    UnknownChannel,
}

#[derive(Debug, thiserror::Error)]
pub enum CodecError {
    #[error("encode/decode failed: {0}")]
    Postcard(#[from] postcard::Error),
    #[error("message of {0} bytes exceeds the frame limit")]
    TooLarge(usize),
}

pub fn encode<T: Serialize>(msg: &T) -> Result<Vec<u8>, CodecError> {
    Ok(postcard::to_stdvec(msg)?)
}

pub fn decode<'a, T: Deserialize<'a>>(bytes: &'a [u8]) -> Result<T, CodecError> {
    Ok(postcard::from_bytes(bytes)?)
}

#[cfg(test)]
mod tests {
    #[test]
    fn names_are_normalized() {
        assert_eq!(normalize_name(None), None);
        assert_eq!(normalize_name(Some("  \t ")), None);
        assert_eq!(normalize_name(Some(" work ")), Some("work".into()));
        assert_eq!(
            normalize_name(Some("a\x1b[31mb\nc\u{9b}")),
            Some("a[31mbc".into())
        );
        let long = "日".repeat(MAX_NAME_CHARS + 5);
        assert_eq!(
            normalize_name(Some(&long)).unwrap().chars().count(),
            MAX_NAME_CHARS
        );
    }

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
            features: vec!["activity".into()],
        });
        roundtrip_client(ClientMsg::Request {
            id: 7,
            body: Request::CreateSession {
                name: Some("main".into()),
                cols: 80,
                rows: 24,
                command: Some(vec!["/bin/sh".into(), "-l".into()]),
                env: vec![("TERM".into(), "xterm-256color".into())],
            },
        });
        roundtrip_client(ClientMsg::Request {
            id: u32::MAX,
            body: Request::Attach {
                session_id: "1".into(),
                pane_id: Some("3".into()),
                last_offset: Some(u64::MAX),
                cols: 1,
                rows: 1,
            },
        });
        roundtrip_client(ClientMsg::Request {
            id: 8,
            body: Request::SplitPane {
                pane_id: "3".into(),
                direction: SplitDirection::Down,
                cols: 80,
                rows: 12,
                command: None,
                env: vec![],
            },
        });
        roundtrip_client(ClientMsg::Input {
            ch: 3,
            bytes: vec![0, 1, 2, 255],
        });
        roundtrip_client(ClientMsg::Ping { nonce: 42 });
    }

    #[test]
    fn server_messages_roundtrip() {
        roundtrip_server(ServerMsg::HelloAck {
            protocol_version: PROTOCOL_VERSION,
            agent_version: "0.1.0".into(),
            features: vec![],
            limits: Limits {
                max_frame: 1 << 24,
                max_input: 1 << 16,
                input_budget: 1 << 20,
            },
        });
        roundtrip_server(ServerMsg::Snapshot {
            ch: 1,
            snapshot: Snapshot {
                offset: 10,
                cols: 80,
                rows: 24,
                data: b"\x1b[H\x1b[Jhello".to_vec(),
            },
        });
        roundtrip_server(ServerMsg::Response {
            id: 1,
            result: Ok(Reply::SessionList {
                sessions: vec![SessionInfo {
                    id: "1".into(),
                    name: None,
                    created_at: 1,
                    last_active: 2,
                    cols: 80,
                    rows: 24,
                    attached_clients: 0,
                    exited: Some(ExitInfo { exit_code: Some(0) }),
                    windows: vec![WindowInfo {
                        id: "1".into(),
                        name: Some("w".into()),
                        layout: Layout::Split {
                            direction: SplitDirection::Right,
                            children: vec![Layout::Pane("1".into()), Layout::Pane("2".into())],
                        },
                        active_pane: "2".into(),
                    }],
                    panes: vec![PaneInfo {
                        id: "1".into(),
                        window_id: "1".into(),
                        cols: 40,
                        rows: 24,
                        attached_clients: 1,
                        last_active: 2,
                        exited: None,
                    }],
                    active_window: "1".into(),
                }],
            }),
        });
        roundtrip_server(ServerMsg::Response {
            id: 2,
            result: Err(ErrorBody::new(ErrorCode::SessionNotFound, "nope")),
        });
        roundtrip_server(ServerMsg::ChannelError {
            ch: 9,
            error: ErrorBody::new(ErrorCode::InputOverflow, "full"),
        });
    }

    #[test]
    fn hot_path_messages_are_compact() {
        // Output header: variant + ch + offset varints; no session id string.
        let msg = ServerMsg::Output {
            ch: 1,
            offset: 1000,
            bytes: Bytes::from(vec![b'x'; 10]),
        };
        assert!(encode(&msg).unwrap().len() <= 10 + 6);
    }

    #[test]
    fn bytes_encode_like_vec() {
        let data = vec![0u8, 1, 200, 255];
        assert_eq!(
            postcard::to_stdvec(&Bytes::from(data.clone())).unwrap(),
            postcard::to_stdvec(&data).unwrap()
        );
    }

    fn pane(id: &str) -> Layout {
        Layout::Pane(id.into())
    }

    #[test]
    fn layout_split_and_remove() {
        let mut l = pane("1");
        assert!(l.split("1", SplitDirection::Right, "2".into()));
        // Same direction joins the existing split, after the target.
        assert!(l.split("1", SplitDirection::Right, "3".into()));
        assert_eq!(l.panes(), ["1", "3", "2"]);
        // Other direction nests.
        assert!(l.split("3", SplitDirection::Down, "4".into()));
        assert_eq!(
            l,
            Layout::Split {
                direction: SplitDirection::Right,
                children: vec![
                    pane("1"),
                    Layout::Split {
                        direction: SplitDirection::Down,
                        children: vec![pane("3"), pane("4")],
                    },
                    pane("2"),
                ],
            }
        );
        assert!(!l.split("9", SplitDirection::Down, "5".into()));
        // A split left with one child collapses into it.
        assert!(l.remove("4"));
        assert_eq!(l.panes(), ["1", "3", "2"]);
        assert!(matches!(&l, Layout::Split { children, .. } if children[1] == pane("3")));
        assert!(l.remove("1") && l.remove("2"));
        assert_eq!(l, pane("3"));
        assert!(l.remove("9"));
        assert!(!l.remove("3"));
    }

    #[test]
    fn garbage_is_rejected() {
        assert!(decode::<ClientMsg>(&[0xff, 0xff, 0xff]).is_err());
    }
}
