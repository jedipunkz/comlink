#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use comlink_core::session::SessionEvent;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::timeout;

pub const WAIT: Duration = Duration::from_secs(15);

pub fn agent_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_comlink-agent"))
}

/// Collect events until `pred` matches one; returns all text seen.
pub async fn wait_for(
    rx: &mut UnboundedReceiver<SessionEvent>,
    mut pred: impl FnMut(&SessionEvent, &str) -> bool,
) -> String {
    let mut text = String::new();
    timeout(WAIT, async {
        loop {
            let ev = rx.recv().await.expect("event stream ended");
            if let SessionEvent::Output(b) | SessionEvent::Reset(b) = &ev {
                text.push_str(&String::from_utf8_lossy(b));
            }
            if pred(&ev, &text) {
                return;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out; seen: {text:?}"));
    text
}

/// Kills the daemon started by `comlink-agent bridge` in `runtime_dir`.
pub struct DaemonReaper(pub PathBuf);

impl Drop for DaemonReaper {
    fn drop(&mut self) {
        kill_daemon(&self.0);
    }
}

pub fn daemon_pid(runtime_dir: &Path) -> Option<i32> {
    std::fs::read_to_string(runtime_dir.join("daemon.lock"))
        .ok()?
        .trim()
        .parse()
        .ok()
}

pub fn kill_daemon(runtime_dir: &Path) {
    if let Some(pid) = daemon_pid(runtime_dir) {
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(pid),
            nix::sys::signal::Signal::SIGTERM,
        );
    }
}
