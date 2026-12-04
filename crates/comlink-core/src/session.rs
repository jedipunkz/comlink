//! Events of an attached session, and [`spawn`]: one session on its own
//! host connection.
//!
//! Applications with several sessions on a host should use
//! [`HostClient`](crate::HostClient) directly so the sessions share one
//! connection; `spawn` is the single-session shortcut.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use comlink_proto::{ResumeMode, SessionId};
use tokio::sync::mpsc;

use crate::host::{self, HostConfig, SessionStream, TerminalMode};
use crate::{Endpoint, TerminalState};

#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub endpoint: Endpoint,
    pub client_name: String,
    pub session_id: SessionId,
    pub cols: u16,
    pub rows: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionEvent {
    Connected {
        mode: ResumeMode,
    },
    Disconnected {
        reason: String,
        retry_in: Duration,
    },
    /// Terminal must be reset, then `data` written.
    Reset(Vec<u8>),
    Output(Vec<u8>),
    /// Input was discarded because the offline buffer is full.
    InputDropped(usize),
    /// The agent discarded input because the program has not read earlier
    /// input yet (e.g. it is busy or stopped). The connection stays up.
    InputRejected,
    /// The session's process exited. The event stream ends after this.
    Exited {
        exit_code: Option<u32>,
    },
    /// Unrecoverable error (e.g. session not found, host key changed). The
    /// event stream ends after this.
    Fatal(String),
}

/// Control handle of a session started with [`spawn`]. Dropping it (all
/// clones) detaches; the session keeps running on the agent.
#[derive(Clone)]
pub struct SessionHandle {
    stream: SessionStream,
}

impl SessionHandle {
    pub fn input(&self, bytes: Vec<u8>) {
        self.stream.input(bytes);
    }

    pub fn resize(&self, cols: u16, rows: u16) {
        self.stream.resize(cols, rows);
    }

    /// Drop the current connection (if any) and reconnect immediately, e.g.
    /// on a network change.
    pub fn reconnect_now(&self) {
        self.stream.reconnect_now();
    }

    pub fn detach(&self) {
        self.stream.detach();
    }

    /// Client-side terminal model, for UIs that render cells themselves.
    pub fn terminal(&self) -> Arc<Mutex<TerminalState>> {
        self.stream
            .terminal()
            .expect("spawn attaches in emulated mode")
    }
}

/// Attach to one session over a connection of its own, keeping it attached
/// across disconnects. The connection closes when the session is detached.
pub fn spawn(cfg: SessionConfig) -> (SessionHandle, mpsc::UnboundedReceiver<SessionEvent>) {
    let host = host::spawn_single(HostConfig {
        endpoint: cfg.endpoint,
        client_name: cfg.client_name,
    });
    let (stream, events) = host.attach(cfg.session_id, cfg.cols, cfg.rows, TerminalMode::Emulated);
    (SessionHandle { stream }, events)
}
