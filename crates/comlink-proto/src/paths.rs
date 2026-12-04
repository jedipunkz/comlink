//! Default filesystem locations shared by the agent and local clients.

use std::path::PathBuf;

/// `$XDG_RUNTIME_DIR/comlink`, else `~/.local/state/comlink/run`.
pub fn default_runtime_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(dir).join("comlink"));
    }
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(|home| PathBuf::from(home).join(".local/state/comlink/run"))
}

pub const DAEMON_SOCKET: &str = "daemon.sock";
pub const DAEMON_LOCK: &str = "daemon.lock";
