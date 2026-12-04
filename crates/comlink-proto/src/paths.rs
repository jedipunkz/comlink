//! Default filesystem locations shared by the agent and local clients.

use std::ffi::OsStr;
use std::path::PathBuf;

pub const DAEMON_SOCKET: &str = "daemon.sock";
pub const DAEMON_LOCK: &str = "daemon.lock";

/// Longest socket path we use; Linux allows 107 bytes plus NUL.
pub const MAX_SOCKET_PATH: usize = 100;

/// Default runtime directory for the user with home `home` and uid `uid`.
///
/// `~/.local/state/comlink/run`: persistent and the same in every login
/// context (SSH with or without PAM, cron, `su`, systemd units). Not
/// `$XDG_RUNTIME_DIR`, which logind removes when the user's last session
/// ends and which is unset in some contexts, either of which would start a
/// second daemon and orphan the sessions of the first.
///
/// If the socket path would be too long for a Unix socket, or there is no
/// home directory, `/tmp/comlink-<uid>` is used (ownership and mode are
/// checked before use).
pub fn default_runtime_dir(home: Option<&OsStr>, uid: u32) -> PathBuf {
    if let Some(home) = home.filter(|h| !h.is_empty()) {
        let dir = PathBuf::from(home).join(".local/state/comlink/run");
        if dir.join(DAEMON_SOCKET).as_os_str().len() <= MAX_SOCKET_PATH {
            return dir;
        }
    }
    PathBuf::from(format!("/tmp/comlink-{uid}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uses_home_and_falls_back_to_tmp() {
        assert_eq!(
            default_runtime_dir(Some(OsStr::new("/home/me")), 1000),
            PathBuf::from("/home/me/.local/state/comlink/run")
        );
        let long = format!("/home/{}", "x".repeat(80));
        assert_eq!(
            default_runtime_dir(Some(OsStr::new(&long)), 1000),
            PathBuf::from("/tmp/comlink-1000")
        );
        assert_eq!(
            default_runtime_dir(Some(OsStr::new("")), 7),
            PathBuf::from("/tmp/comlink-7")
        );
        assert_eq!(
            default_runtime_dir(None, 7),
            PathBuf::from("/tmp/comlink-7")
        );
    }
}
