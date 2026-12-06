//! Host connection and attached sessions.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use comlink_core::proto::{ResumeMode, SessionInfo, SplitDirection};
use comlink_core::session::SessionEvent;
use comlink_core::ssh::{HostKeyPrompt, KnownHostsFile, SshAuth, SshConfig, UnknownHostPolicy};
use comlink_core::{
    Endpoint, HostClient, HostConfig, HostEvent, SessionStream, TerminalMode, TerminalState,
};
use tokio::task::JoinHandle;

use crate::frame::{Frame, take_frame};
use crate::key::parse_private_key;
use crate::{ComlinkError, RUNTIME, on_runtime};

const CLIENT_NAME: &str = "comlink-android";

#[derive(Debug, Clone, uniffi::Record)]
pub struct HostSettings {
    pub host: String,
    /// 1–65535.
    pub port: u32,
    pub user: String,
    /// Run on the server through the SSH exec channel, e.g.
    /// `comlink-agent bridge`.
    pub agent_command: String,
    /// Decrypted OpenSSH private key, tried first.
    pub private_key_openssh: Option<String>,
    /// Tried after the key.
    pub password: Option<String>,
    /// OpenSSH `known_hosts` file in the app's private storage.
    pub known_hosts_path: String,
}

/// Shown when asking the user whether to trust a host seen for the first
/// time.
#[derive(Debug, Clone, uniffi::Record)]
pub struct HostKeyPromptInfo {
    pub host: String,
    pub port: u32,
    pub algorithm: String,
    /// `SHA256:...`, as printed by `ssh-keygen -lf`.
    pub fingerprint: String,
}

/// Decides about unknown host keys. Called on a background thread; may
/// block until the user answers. A changed key is always refused without
/// asking.
#[uniffi::export(with_foreign)]
pub trait HostKeyVerifier: Send + Sync {
    fn trust_new_host(&self, prompt: HostKeyPromptInfo) -> bool;
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum HostStatus {
    Connected {
        agent_version: String,
    },
    Disconnected {
        reason: String,
        retry_in_ms: u64,
    },
    /// The connection stopped for good (host key, authentication, version).
    Fatal {
        message: String,
    },
}

#[uniffi::export(with_foreign)]
pub trait HostListener: Send + Sync {
    fn on_status(&self, status: HostStatus);
}

/// The program running in the foreground of a pane.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct PaneCommandInfo {
    pub pane_id: String,
    /// Program name without path; `None` if the pane has exited or the
    /// server does not tell.
    pub command: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct SessionSummary {
    pub id: String,
    pub name: Option<String>,
    /// Unix time in seconds.
    pub created_at: u64,
    pub last_active: u64,
    /// Size of the active pane.
    pub cols: u32,
    pub rows: u32,
    /// Clients attached to any pane.
    pub attached_clients: u32,
    /// All panes have exited.
    pub exited: bool,
    pub exit_code: Option<u32>,
    pub windows: Vec<WindowSummary>,
    pub active_window: String,
    /// The pane a plain attach gets.
    pub active_pane: Option<String>,
}

/// A window and its panes. Splits are not described: a phone shows one
/// pane at a time (DESIGN.md §4.4).
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct WindowSummary {
    pub id: String,
    pub name: Option<String>,
    /// In layout order (left to right, top to bottom).
    pub panes: Vec<PaneSummary>,
    pub active_pane: String,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct PaneSummary {
    pub id: String,
    pub cols: u32,
    pub rows: u32,
    pub attached_clients: u32,
    pub exited: bool,
    pub exit_code: Option<u32>,
}

impl From<SessionInfo> for SessionSummary {
    fn from(s: SessionInfo) -> Self {
        let windows = s
            .windows
            .iter()
            .map(|w| WindowSummary {
                id: w.id.clone(),
                name: w.name.clone(),
                panes: w
                    .layout
                    .panes()
                    .into_iter()
                    .filter_map(|id| s.pane(id))
                    .map(|p| PaneSummary {
                        id: p.id.clone(),
                        cols: p.cols.into(),
                        rows: p.rows.into(),
                        attached_clients: p.attached_clients,
                        exited: p.exited.is_some(),
                        exit_code: p.exited.as_ref().and_then(|e| e.exit_code),
                    })
                    .collect(),
                active_pane: w.active_pane.clone(),
            })
            .collect();
        SessionSummary {
            active_pane: s.active_pane().cloned(),
            id: s.id,
            name: s.name,
            created_at: s.created_at,
            last_active: s.last_active,
            cols: s.cols.into(),
            rows: s.rows.into(),
            attached_clients: s.attached_clients,
            exited: s.exited.is_some(),
            exit_code: s.exited.and_then(|e| e.exit_code),
            windows,
            active_window: s.active_window,
        }
    }
}

/// Result of creating a window or splitting a pane.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct PaneCreated {
    pub session: SessionSummary,
    pub pane_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum SessionStatus {
    Connected {
        incremental: bool,
    },
    Disconnected {
        reason: String,
        retry_in_ms: u64,
    },
    /// Call [`ComlinkSession::take_frame`]. Not repeated until it was
    /// called.
    ScreenChanged,
    /// Input typed while offline did not fit the buffer and was dropped.
    InputDropped {
        bytes: u64,
    },
    /// The program is not reading input; it was discarded.
    InputRejected,
    Exited {
        exit_code: Option<u32>,
    },
    Fatal {
        message: String,
    },
}

#[uniffi::export(with_foreign)]
pub trait SessionListener: Send + Sync {
    fn on_status(&self, status: SessionStatus);
}

/// A terminal dimension: at least 1, at most `u16::MAX`.
/// `(cols, rows)` from the app, clamped to what the agent accepts (#37).
fn dims(cols: u32, rows: u32) -> (u16, u16) {
    let narrow = |v: u32| v.min(u16::MAX.into()) as u16;
    comlink_core::proto::clamp_size(narrow(cols), narrow(rows))
}

struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// One connection to a host, shared by all its sessions. Reconnects by
/// itself; closing it (or dropping all references) disconnects.
#[derive(uniffi::Object)]
pub struct ComlinkHost {
    client: HostClient,
    _events: AbortOnDrop,
}

impl ComlinkHost {
    /// Connect to any endpoint (tests use a local socket).
    #[doc(hidden)]
    pub fn connect_endpoint(endpoint: Endpoint, listener: Arc<dyn HostListener>) -> Arc<Self> {
        let _rt = RUNTIME.enter();
        let (client, mut events) = HostClient::spawn(HostConfig {
            endpoint,
            client_name: CLIENT_NAME.into(),
        });
        let pump = RUNTIME.spawn(async move {
            while let Some(ev) = events.recv().await {
                listener.on_status(match ev {
                    HostEvent::Connected(info) => HostStatus::Connected {
                        agent_version: info.agent_version,
                    },
                    HostEvent::Disconnected { reason, retry_in } => HostStatus::Disconnected {
                        reason,
                        retry_in_ms: retry_in.as_millis() as u64,
                    },
                    HostEvent::Fatal(message) => HostStatus::Fatal { message },
                });
            }
        });
        Arc::new(ComlinkHost {
            client,
            _events: AbortOnDrop(pump),
        })
    }
}

#[uniffi::export]
impl ComlinkHost {
    /// Start connecting over SSH. Progress is reported to `listener`.
    #[uniffi::constructor]
    pub fn connect(
        settings: HostSettings,
        verifier: Arc<dyn HostKeyVerifier>,
        listener: Arc<dyn HostListener>,
    ) -> Result<Arc<Self>, ComlinkError> {
        let port = u16::try_from(settings.port)
            .ok()
            .filter(|&p| p != 0)
            .ok_or_else(|| {
                ComlinkError::InvalidSettings(format!(
                    "port {} is not between 1 and 65535",
                    settings.port
                ))
            })?;
        let mut auth = Vec::new();
        if let Some(key) = &settings.private_key_openssh {
            auth.push(SshAuth::Key(Arc::new(parse_private_key(key)?)));
        }
        if let Some(password) = settings.password {
            auth.push(SshAuth::Password(password));
        }
        if auth.is_empty() {
            return Err(ComlinkError::InvalidSettings(
                "no private key or password".into(),
            ));
        }
        let ask = move |p: &HostKeyPrompt| {
            verifier.trust_new_host(HostKeyPromptInfo {
                host: p.host.clone(),
                port: p.port.into(),
                algorithm: p.algorithm.clone(),
                fingerprint: p.fingerprint.clone(),
            })
        };
        let cfg = SshConfig {
            host: settings.host,
            port,
            user: settings.user,
            auth,
            agent_command: settings.agent_command,
            host_keys: Arc::new(KnownHostsFile {
                path: PathBuf::from(settings.known_hosts_path),
            }),
            unknown_host: UnknownHostPolicy::Ask(Arc::new(ask)),
        };
        Ok(Self::connect_endpoint(
            Endpoint::Ssh(Arc::new(cfg)),
            listener,
        ))
    }

    /// Sessions on the host. Waits while offline.
    pub async fn list_sessions(&self) -> Result<Vec<SessionSummary>, ComlinkError> {
        let client = self.client.clone();
        let list = on_runtime(async move { client.list_sessions().await }).await?;
        Ok(list.into_iter().map(Into::into).collect())
    }

    /// Start a session running the user's login shell.
    pub async fn create_session(
        &self,
        name: Option<String>,
        cols: u32,
        rows: u32,
    ) -> Result<SessionSummary, ComlinkError> {
        let (cols, rows) = dims(cols, rows);
        let client = self.client.clone();
        let info =
            on_runtime(async move { client.create_session(name, cols, rows, None).await }).await?;
        Ok(info.into())
    }

    /// Set a session's name; `None` or blank removes it. The agent trims it
    /// and keeps at most 64 characters.
    pub async fn rename_session(
        &self,
        session_id: String,
        name: Option<String>,
    ) -> Result<SessionSummary, ComlinkError> {
        let client = self.client.clone();
        let session =
            on_runtime(async move { client.rename_session(&session_id, name).await }).await?;
        Ok(session.into())
    }

    /// The foreground program of each pane of a session. Fails with an
    /// "unsupported" error on agents that predate it.
    pub async fn pane_commands(
        &self,
        session_id: String,
    ) -> Result<Vec<PaneCommandInfo>, ComlinkError> {
        let client = self.client.clone();
        let panes = on_runtime(async move { client.pane_commands(&session_id).await }).await?;
        Ok(panes
            .into_iter()
            .map(|p| PaneCommandInfo {
                pane_id: p.pane_id,
                command: p.command,
            })
            .collect())
    }

    /// Terminate a session's processes. Returns once it has exited.
    pub async fn kill_session(&self, session_id: String) -> Result<(), ComlinkError> {
        let client = self.client.clone();
        on_runtime(async move { client.kill_session(&session_id).await }).await?;
        Ok(())
    }

    /// Add a window running the user's shell to a session. It becomes the
    /// active window.
    pub async fn create_window(
        &self,
        session_id: String,
        name: Option<String>,
        cols: u32,
        rows: u32,
    ) -> Result<PaneCreated, ComlinkError> {
        let (cols, rows) = dims(cols, rows);
        let client = self.client.clone();
        let (session, pane_id) = on_runtime(async move {
            client
                .create_window(&session_id, name, cols, rows, None)
                .await
        })
        .await?;
        Ok(PaneCreated {
            session: session.into(),
            pane_id,
        })
    }

    /// Split a pane: the new pane (the user's shell) goes right of it, or
    /// below it if `down`. It becomes the active pane.
    pub async fn split_pane(
        &self,
        pane_id: String,
        down: bool,
        cols: u32,
        rows: u32,
    ) -> Result<PaneCreated, ComlinkError> {
        let (cols, rows) = dims(cols, rows);
        let direction = if down {
            SplitDirection::Down
        } else {
            SplitDirection::Right
        };
        let client = self.client.clone();
        let (session, pane_id) = on_runtime(async move {
            client
                .split_pane(&pane_id, direction, cols, rows, None)
                .await
        })
        .await?;
        Ok(PaneCreated {
            session: session.into(),
            pane_id,
        })
    }

    /// Make a pane and its window the active ones of their session.
    pub async fn select_pane(&self, pane_id: String) -> Result<(), ComlinkError> {
        let client = self.client.clone();
        on_runtime(async move { client.select_pane(&pane_id).await }).await?;
        Ok(())
    }

    /// Terminate a pane's processes and remove it. Returns once it has
    /// exited.
    pub async fn kill_pane(&self, pane_id: String) -> Result<(), ComlinkError> {
        let client = self.client.clone();
        on_runtime(async move { client.kill_pane(&pane_id).await }).await?;
        Ok(())
    }

    /// Attach to a pane of a session (`None`: its active pane) and keep it
    /// attached across reconnects.
    pub fn attach(
        &self,
        session_id: String,
        pane_id: Option<String>,
        cols: u32,
        rows: u32,
        listener: Arc<dyn SessionListener>,
    ) -> Arc<ComlinkSession> {
        let (cols, rows) = dims(cols, rows);
        let _rt = RUNTIME.enter();
        let (stream, mut events) =
            self.client
                .attach_pane(session_id, pane_id, cols, rows, TerminalMode::Emulated);
        let terminal = stream.terminal().expect("emulated streams have a terminal");
        let dirty = Arc::new(AtomicBool::new(false));
        let pump = RUNTIME.spawn({
            let dirty = Arc::clone(&dirty);
            async move {
                while let Some(ev) = events.recv().await {
                    let status = match ev {
                        SessionEvent::Output(_) | SessionEvent::Reset(_) => {
                            if dirty.swap(true, Ordering::AcqRel) {
                                continue;
                            }
                            SessionStatus::ScreenChanged
                        }
                        SessionEvent::Connected { mode } => SessionStatus::Connected {
                            incremental: mode == ResumeMode::Incremental,
                        },
                        SessionEvent::Disconnected { reason, retry_in } => {
                            SessionStatus::Disconnected {
                                reason,
                                retry_in_ms: retry_in.as_millis() as u64,
                            }
                        }
                        SessionEvent::InputDropped(n) => {
                            SessionStatus::InputDropped { bytes: n as u64 }
                        }
                        SessionEvent::InputRejected => SessionStatus::InputRejected,
                        SessionEvent::Exited { exit_code } => SessionStatus::Exited { exit_code },
                        SessionEvent::Fatal(message) => SessionStatus::Fatal { message },
                    };
                    listener.on_status(status);
                }
            }
        });
        Arc::new(ComlinkSession {
            stream,
            terminal,
            dirty,
            _events: AbortOnDrop(pump),
        })
    }

    /// Drop the connection and reconnect now (e.g. after a network change).
    pub fn reconnect_now(&self) {
        self.client.reconnect_now();
    }

    /// Disconnect and stay offline until `resume` (the app went to the
    /// background). Attached sessions are kept and catch up on resume.
    pub fn pause(&self) {
        self.client.pause();
    }

    /// Connect again after `pause`.
    pub fn resume(&self) {
        self.client.resume();
    }
}

/// One attached pane. Closing it detaches; the pane keeps running.
#[derive(uniffi::Object)]
pub struct ComlinkSession {
    stream: SessionStream,
    terminal: Arc<Mutex<TerminalState>>,
    dirty: Arc<AtomicBool>,
    _events: AbortOnDrop,
}

impl ComlinkSession {
    fn with_terminal<R>(&self, f: impl FnOnce(&mut TerminalState) -> R) -> R {
        f(&mut self.terminal.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

#[uniffi::export]
impl ComlinkSession {
    pub fn input(&self, bytes: Vec<u8>) {
        self.stream.input(bytes);
    }

    pub fn resize(&self, cols: u32, rows: u32) {
        let (cols, rows) = dims(cols, rows);
        self.stream.resize(cols, rows);
    }

    pub fn detach(&self) {
        self.stream.detach();
    }

    /// Rows changed since the previous call (all rows the first time and
    /// after a reset or resize).
    pub fn take_frame(&self) -> Frame {
        self.dirty.store(false, Ordering::Release);
        self.with_terminal(take_frame)
    }

    /// Show the screen `lines` back in the scrollback (0 = live). Returns
    /// the offset now shown.
    pub fn scroll_to(&self, lines: u32) -> u32 {
        self.with_terminal(|t| t.set_view_offset(lines as usize) as u32)
    }

    /// Text of the visible screen, rows separated by `\n`.
    pub fn screen_text(&self) -> String {
        self.with_terminal(|t| t.screen().contents())
    }
}
