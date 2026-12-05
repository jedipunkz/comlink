//! Sessions of windows of panes, each pane a PTY that outlives client
//! connections (DESIGN.md §4.2, §5).
//!
//! ```text
//! SessionManager ─┬─ sessions: id → windows → layout of pane IDs
//!                 └─ panes:    id → PaneHandle ──(messages)──▶ actor task
//!                                                             ├─ PaneCore (ring + vt100)
//!                                                             ├─ PtyBackend (LocalPty)
//!                                                             └─ subscribers (one per attached client)
//! ```

pub mod actor;
pub mod core;
pub mod pty;
mod registry;

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

pub use actor::{Attachment, Gone, PaneHandle, PaneStatus, SubEvent};
pub use core::{PaneCore, Resume};
pub use pty::InputError;
pub use registry::{ManagerError, SessionManager};

/// Input bytes a pane accepts before the program has read them.
pub const INPUT_BUDGET: usize = 1 << 20;

#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub shell: PathBuf,
    pub scrollback_bytes: usize,
    pub snapshot_scrollback_lines: usize,
    /// Panes over all sessions.
    pub max_panes: usize,
}

/// What to run in a new pane.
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

/// First output offset of a new PTY (DESIGN.md §5.1): nanoseconds since the
/// epoch, so that offsets of an earlier PTY under the same pane ID are
/// always smaller.
pub(crate) fn stream_base() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0)
}
