//! `comlink-agent bridge`: relays stdin/stdout to the daemon socket.
//!
//! Run by sshd through an exec channel (DESIGN.md §6.2). Starts the daemon if
//! it is not running.

use std::fs::OpenOptions;
use std::io::ErrorKind;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use tokio::io::AsyncWriteExt;
use tokio::net::UnixStream;

use crate::runtime::RuntimeDir;

const DAEMON_START_TIMEOUT: Duration = Duration::from_secs(5);

/// Environment passed to an auto-started daemon (and so to its sessions).
/// Everything else, in particular the SSH connection's `SSH_AUTH_SOCK`,
/// stays with the bridge (#6).
fn keep_env(name: &str) -> bool {
    matches!(
        name,
        "HOME" | "USER" | "LOGNAME" | "SHELL" | "PATH" | "LANG" | "TZ" | "TMPDIR" | "RUST_LOG"
    ) || name.starts_with("LC_")
        || (name.starts_with("XDG_") && !name.starts_with("XDG_SESSION_"))
}
/// After the client side closes, wait this long for the daemon side to drain.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

pub async fn run(rt: RuntimeDir) -> anyhow::Result<()> {
    rt.ensure()?;
    let stream = connect_or_start(&rt).await?;
    let (mut from_daemon, mut to_daemon) = stream.into_split();
    let mut stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();

    let up = async {
        let r = tokio::io::copy(&mut stdin, &mut to_daemon).await;
        let _ = to_daemon.shutdown().await;
        r
    };
    let down = async {
        let r = tokio::io::copy(&mut from_daemon, &mut stdout).await;
        let _ = stdout.flush().await;
        r
    };
    tokio::pin!(up, down);
    tokio::select! {
        r = &mut down => { r.context("daemon -> client")?; }
        r = &mut up => {
            r.context("client -> daemon")?;
            let _ = tokio::time::timeout(DRAIN_TIMEOUT, down).await;
        }
    }
    Ok(())
}

async fn connect_or_start(rt: &RuntimeDir) -> anyhow::Result<UnixStream> {
    let sock = rt.socket_path();
    match UnixStream::connect(&sock).await {
        Ok(s) => return Ok(s),
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused) => {}
        Err(e) => return Err(e).with_context(|| format!("connect {}", sock.display())),
    }
    spawn_daemon(rt)?;
    let deadline = Instant::now() + DAEMON_START_TIMEOUT;
    loop {
        match UnixStream::connect(&sock).await {
            Ok(s) => return Ok(s),
            Err(e) if Instant::now() >= deadline => {
                bail!(
                    "daemon did not start within {:?} ({e}); see {}",
                    DAEMON_START_TIMEOUT,
                    rt.root().join("daemon.log").display()
                )
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    }
}

/// Start `comlink-agent daemon` in a new session so that it outlives this
/// bridge and the SSH connection.
fn spawn_daemon(rt: &RuntimeDir) -> anyhow::Result<()> {
    let exe = std::env::current_exe().context("locate comlink-agent executable")?;
    let log_path = rt.root().join("daemon.log");
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&log_path)
        .with_context(|| format!("open {}", log_path.display()))?;
    let mut cmd = Command::new(exe);
    cmd.env_clear()
        .envs(std::env::vars_os().filter(|(k, _)| k.to_str().is_some_and(keep_env)));
    if let Some(home) = std::env::var_os("HOME") {
        cmd.current_dir(home);
    } else {
        cmd.current_dir("/");
    }
    cmd.arg("daemon")
        .arg("--runtime-dir")
        .arg(rt.root())
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    // SAFETY: setsid is async-signal-safe and touches no Rust state.
    unsafe {
        cmd.pre_exec(|| {
            nix::unistd::setsid().map_err(std::io::Error::from)?;
            Ok(())
        });
    }
    let child = cmd.spawn().context("spawn daemon")?;
    tracing::debug!(pid = child.id(), "daemon started");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::keep_env;

    #[test]
    fn daemon_environment_allowlist() {
        for k in [
            "HOME",
            "PATH",
            "LANG",
            "LC_ALL",
            "XDG_CONFIG_HOME",
            "XDG_RUNTIME_DIR",
        ] {
            assert!(keep_env(k), "{k}");
        }
        for k in [
            "SSH_AUTH_SOCK",
            "SSH_CONNECTION",
            "DISPLAY",
            "XDG_SESSION_ID",
            "LD_PRELOAD",
            "AWS_SECRET_ACCESS_KEY",
        ] {
            assert!(!keep_env(k), "{k}");
        }
    }
}
