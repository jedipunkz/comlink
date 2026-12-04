//! `comlink-agent daemon`: owns sessions and serves clients on a Unix socket.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;

use anyhow::Context;
use tokio::net::UnixListener;
use tokio::signal::unix::{SignalKind, signal};

use crate::runtime::RuntimeDir;
use crate::server::serve;
use crate::session::{SessionConfig, SessionManager};

pub async fn run(rt: RuntimeDir, cfg: SessionConfig) -> anyhow::Result<()> {
    rt.ensure()?;
    let _lock = rt.lock()?;

    let sock = rt.socket_path();
    // We hold the lock, so an existing socket is stale.
    match fs::remove_file(&sock) {
        Ok(()) => tracing::info!(path = %sock.display(), "removed stale socket"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("remove {}", sock.display())),
    }
    let listener = UnixListener::bind(&sock).with_context(|| format!("bind {}", sock.display()))?;
    fs::set_permissions(&sock, fs::Permissions::from_mode(0o600))?;
    tracing::info!(path = %sock.display(), pid = std::process::id(), "listening");

    let manager = Arc::new(SessionManager::new(cfg));
    let mut term = signal(SignalKind::terminate())?;
    let result = tokio::select! {
        r = serve(listener, manager) => r.context("accept loop"),
        _ = tokio::signal::ctrl_c() => Ok(()),
        _ = term.recv() => Ok(()),
    };
    tracing::info!("shutting down; running sessions are terminated");
    let _ = fs::remove_file(&sock);
    result
}
