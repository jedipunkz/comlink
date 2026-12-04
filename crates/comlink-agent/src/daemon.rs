//! `comlink-agent daemon`: owns sessions and serves clients on a Unix socket.

use std::fs;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use tokio::signal::unix::{SignalKind, signal};
use tokio::task::JoinHandle;

use crate::runtime::{DaemonLock, FileId, RuntimeDir, path_id};
use crate::server::serve;
use crate::session::{SessionConfig, SessionManager};

/// How often the daemon checks that its socket and lock file still exist.
pub const WATCHDOG_INTERVAL: Duration = Duration::from_secs(10);

pub async fn run(rt: RuntimeDir, cfg: SessionConfig) -> anyhow::Result<()> {
    run_with_watchdog(rt, cfg, WATCHDOG_INTERVAL).await
}

/// The socket, the lock and the accept loop serving that socket.
struct Endpoint {
    lock: DaemonLock,
    socket: FileId,
    accept: JoinHandle<std::io::Result<()>>,
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

fn open_endpoint(rt: &RuntimeDir, manager: &Arc<SessionManager>) -> anyhow::Result<Endpoint> {
    rt.ensure()?;
    let lock = rt.lock()?;
    let (listener, socket) = rt.bind()?;
    tracing::info!(path = %rt.socket_path().display(), pid = std::process::id(), "listening");
    let accept = tokio::spawn(serve(listener, Arc::clone(manager)));
    Ok(Endpoint {
        lock,
        socket,
        accept,
    })
}

pub async fn run_with_watchdog(
    rt: RuntimeDir,
    cfg: SessionConfig,
    watchdog: Duration,
) -> anyhow::Result<()> {
    let manager = Arc::new(SessionManager::new(cfg));
    let mut endpoint = Some(open_endpoint(&rt, &manager)?);
    let mut term = signal(SignalKind::terminate())?;
    let mut tick = tokio::time::interval(watchdog);
    tick.reset();

    let result = loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break Ok(()),
            _ = term.recv() => break Ok(()),
            _ = tick.tick() => check(&rt, &manager, &mut endpoint),
            r = accept_finished(&mut endpoint) => {
                break r.context("accept loop");
            }
        }
    };
    tracing::info!("shutting down; running sessions are terminated");
    if let Some(ep) = &endpoint
        && path_id(&rt.socket_path()) == Some(ep.socket)
    {
        let _ = fs::remove_file(rt.socket_path());
    }
    result
}

async fn accept_finished(endpoint: &mut Option<Endpoint>) -> std::io::Result<()> {
    match endpoint {
        Some(ep) => match (&mut ep.accept).await {
            Ok(r) => r,
            Err(e) => Err(std::io::Error::other(e)),
        },
        None => std::future::pending().await,
    }
}

/// Make sure clients can still reach this daemon.
///
/// The runtime directory, the socket or the lock file can disappear while
/// the daemon runs (a tmp cleaner, `rm -rf`, logind removing
/// `$XDG_RUNTIME_DIR` when a custom `--runtime-dir` points there). Without a
/// socket clients cannot reach the sessions, and without the lock file the
/// next `bridge` would start a second daemon. Both are re-created.
///
/// If another daemon has already taken over the directory, this one cannot
/// serve it any more. It keeps running so that its sessions are not killed,
/// and logs an error; its sessions end when their programs exit.
fn check(rt: &RuntimeDir, manager: &Arc<SessionManager>, endpoint: &mut Option<Endpoint>) {
    let Some(ep) = endpoint else { return };
    let lock_ok = ep.lock.is_current();
    let socket_ok = path_id(&rt.socket_path()) == Some(ep.socket);
    if lock_ok && socket_ok {
        return;
    }
    tracing::warn!(
        lock_ok,
        socket_ok,
        dir = %rt.root().display(),
        "runtime files were removed or replaced; re-creating them"
    );
    // Release the old lock and socket first: the new lock must be taken on
    // the file now at the path.
    *endpoint = None;
    match open_endpoint(rt, manager) {
        Ok(ep) => *endpoint = Some(ep),
        Err(e) => tracing::error!(
            error = format!("{e:#}"),
            "cannot serve the runtime directory any more; existing sessions keep running but \
             are unreachable"
        ),
    }
}
