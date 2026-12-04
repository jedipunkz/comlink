//! `comlink-agent daemon`: owns sessions and serves clients on a Unix socket.
//! Saves its sessions and restores them on the next start (DESIGN.md §5.6).

use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use tokio::signal::unix::{SignalKind, signal};
use tokio::task::JoinHandle;

use crate::runtime::{DaemonLock, FileId, OpenDir, RuntimeDir, path_id};
use crate::server::serve;
use crate::session::{SessionConfig, SessionManager};

/// How often the daemon checks that its socket and lock file still exist.
pub const WATCHDOG_INTERVAL: Duration = Duration::from_secs(10);
/// How often changed panes are saved (DESIGN.md §5.6.2).
pub const SAVE_INTERVAL: Duration = Duration::from_secs(10);

pub async fn run(rt: RuntimeDir, cfg: SessionConfig, restore: bool) -> anyhow::Result<()> {
    run_with_watchdog(rt, cfg, WATCHDOG_INTERVAL, restore).await
}

/// The socket, the lock and the accept loop serving that socket.
struct Endpoint {
    dir: OpenDir,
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
    let dir = rt.ensure()?;
    let lock = dir.lock()?;
    serve_dir(dir, lock, manager)
}

/// Bind the socket and accept clients. Call while holding the lock.
fn serve_dir(
    dir: OpenDir,
    lock: DaemonLock,
    manager: &Arc<SessionManager>,
) -> anyhow::Result<Endpoint> {
    let rt = dir.runtime().clone();
    let (listener, socket) = dir.bind()?;
    tracing::info!(path = %rt.socket_path().display(), pid = std::process::id(), "listening");
    let accept = tokio::spawn(serve(listener, Arc::clone(manager)));
    Ok(Endpoint {
        dir,
        lock,
        socket,
        accept,
    })
}

/// `restore`: restore saved sessions at start and save them while running
/// (`--no-restore` turns both off).
pub async fn run_with_watchdog(
    rt: RuntimeDir,
    cfg: SessionConfig,
    watchdog: Duration,
    restore: bool,
) -> anyhow::Result<()> {
    let manager = Arc::new(SessionManager::new(cfg));
    let dir = rt.ensure()?;
    let lock = dir.lock()?;
    // Restore before the first client can connect: clients must not see a
    // half-restored list.
    if restore {
        match dir.state() {
            Ok(state) => manager.restore(state).await,
            Err(e) => tracing::error!(
                error = format!("{e:#}"),
                "cannot open the state directory; sessions are not saved"
            ),
        }
    }
    let mut endpoint = Some(serve_dir(dir, lock, &manager)?);
    let mut term = signal(SignalKind::terminate())?;
    let mut tick = tokio::time::interval(watchdog);
    tick.reset();
    let mut save = tokio::time::interval(SAVE_INTERVAL);
    save.reset();

    let result = loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => break Ok(()),
            _ = term.recv() => break Ok(()),
            _ = tick.tick() => check(&rt, &manager, &mut endpoint, restore).await,
            _ = save.tick(), if restore => manager.save(false).await,
            r = accept_finished(&mut endpoint) => {
                break r.context("accept loop");
            }
        }
    };
    if let Some(ep) = &endpoint {
        ep.dir.remove_socket(ep.socket);
    }
    manager.save(true).await;
    tracing::info!("shutting down; state saved, running programs are terminated");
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
async fn check(
    rt: &RuntimeDir,
    manager: &Arc<SessionManager>,
    endpoint: &mut Option<Endpoint>,
    restore: bool,
) {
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
        Ok(ep) => {
            // The saved state went with the old directory: start over in
            // the new one.
            if restore {
                match ep.dir.state() {
                    Ok(state) => {
                        manager.set_state_dir(state);
                        manager.save(true).await;
                    }
                    Err(e) => {
                        tracing::error!(error = format!("{e:#}"), "cannot open the state directory")
                    }
                }
            }
            *endpoint = Some(ep);
        }
        Err(e) => tracing::error!(
            error = format!("{e:#}"),
            "cannot serve the runtime directory any more; existing sessions keep running but \
             are unreachable"
        ),
    }
}
