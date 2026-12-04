use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, bail};
use clap::Parser;
use comlink_agent::{SessionConfig, SessionManager, serve};
use tracing_subscriber::EnvFilter;

/// comlink agent: persistent terminal sessions for remote clients.
#[derive(Debug, Parser)]
#[command(version)]
struct Args {
    /// Address to listen on. Only loopback addresses are accepted until
    /// device authentication is implemented; reach the agent through an SSH
    /// tunnel or VPN meanwhile.
    #[arg(long, default_value = "127.0.0.1:7443")]
    listen: SocketAddr,

    /// Shell for new sessions. Defaults to $SHELL, then /bin/sh.
    #[arg(long)]
    shell: Option<PathBuf>,

    /// Output bytes retained per session for incremental resume.
    #[arg(long, default_value_t = 4 * 1024 * 1024)]
    scrollback_bytes: usize,

    /// Scrollback lines included in snapshots.
    #[arg(long, default_value_t = 2000)]
    snapshot_scrollback_lines: usize,

    /// Maximum number of sessions (running + exited).
    #[arg(long, default_value_t = 32)]
    max_sessions: usize,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();
    let args = Args::parse();

    if !args.listen.ip().is_loopback() {
        bail!(
            "refusing to listen on non-loopback address {}: authentication is not implemented yet",
            args.listen
        );
    }
    if args.scrollback_bytes == 0 || args.max_sessions == 0 {
        bail!("--scrollback-bytes and --max-sessions must be > 0");
    }

    let shell = args
        .shell
        .or_else(|| std::env::var_os("SHELL").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("/bin/sh"));
    let manager = Arc::new(SessionManager::new(SessionConfig {
        shell,
        scrollback_bytes: args.scrollback_bytes,
        snapshot_scrollback_lines: args.snapshot_scrollback_lines,
        max_sessions: args.max_sessions,
    }));

    let listener = tokio::net::TcpListener::bind(args.listen)
        .await
        .with_context(|| format!("bind {}", args.listen))?;
    tracing::info!(addr = %listener.local_addr()?, "listening");

    tokio::select! {
        r = serve(listener, manager) => r.context("accept loop"),
        _ = tokio::signal::ctrl_c() => {
            tracing::info!("shutting down; all sessions will be terminated");
            Ok(())
        }
    }
}
