//! PTY sessions that outlive client connections (DESIGN.md §4.2, §5).
//!
//! ```text
//! SessionManager ── id → SessionHandle ──(messages)──▶ actor task
//!                                                     ├─ SessionCore (ring + vt100)
//!                                                     ├─ PtyBackend  (LocalPty)
//!                                                     └─ subscribers (one per attached client)
//! ```

pub mod actor;
pub mod core;
pub mod pty;
mod registry;

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

pub use actor::{Attachment, Gone, SessionHandle, SubEvent};
pub use core::{Resume, SessionCore};
pub use pty::InputError;
pub use registry::{ManagerError, SessionManager};

/// Input bytes a session accepts before the program has read them.
pub const INPUT_BUDGET: usize = 1 << 20;

#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub shell: PathBuf,
    pub scrollback_bytes: usize,
    pub snapshot_scrollback_lines: usize,
    pub max_sessions: usize,
}

#[derive(Debug, Clone)]
pub struct SpawnRequest {
    pub name: Option<String>,
    pub cols: u16,
    pub rows: u16,
    pub command: Option<Vec<String>>,
    pub env: Vec<(String, String)>,
}

pub(crate) fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
