use std::path::PathBuf;

use anyhow::bail;
use clap::{Args, Parser, Subcommand};
use comlink_agent::{RuntimeDir, SessionConfig, bridge, daemon};
use tracing_subscriber::EnvFilter;

/// comlink agent: persistent terminal sessions for remote clients.
#[derive(Debug, Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Debug, Subcommand)]
enum Cmd {
    /// Run the daemon in the foreground.
    Daemon(DaemonArgs),
    /// Relay stdin/stdout to the daemon, starting it if needed.
    /// Used as the SSH exec command by clients.
    Bridge {
        #[arg(long)]
        runtime_dir: Option<PathBuf>,
    },
}

#[derive(Debug, Args)]
struct DaemonArgs {
    /// Directory for the socket and lock file.
    /// Default: ~/.local/state/comlink/run (/tmp/comlink-UID if that path is
    /// too long for a socket).
    #[arg(long)]
    runtime_dir: Option<PathBuf>,

    /// Interval of the check that re-creates a removed socket or lock file.
    #[arg(long, hide = true, default_value_t = 10_000)]
    watchdog_ms: u64,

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
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Daemon(args) => {
            tracing_subscriber::fmt()
                .with_env_filter(
                    EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
                )
                .init();
            if args.scrollback_bytes == 0 || args.max_sessions == 0 {
                bail!("--scrollback-bytes and --max-sessions must be > 0");
            }
            let shell = args
                .shell
                .or_else(|| std::env::var_os("SHELL").map(PathBuf::from))
                .unwrap_or_else(|| PathBuf::from("/bin/sh"));
            let cfg = SessionConfig {
                shell,
                scrollback_bytes: args.scrollback_bytes,
                snapshot_scrollback_lines: args.snapshot_scrollback_lines,
                max_sessions: args.max_sessions,
            };
            daemon::run_with_watchdog(
                RuntimeDir::resolve(args.runtime_dir)?,
                cfg,
                std::time::Duration::from_millis(args.watchdog_ms.max(100)),
            )
            .await
        }
        Cmd::Bridge { runtime_dir } => {
            // stdout carries the protocol: log to stderr only, warnings only.
            tracing_subscriber::fmt()
                .with_writer(std::io::stderr)
                .with_env_filter(
                    EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()),
                )
                .init();
            let result = bridge::run(RuntimeDir::resolve(runtime_dir)?).await;
            if let Err(e) = &result {
                eprintln!("comlink-agent bridge: {e:#}");
            }
            // tokio's stdin reader thread may still be blocked in read(2);
            // exit without waiting for it.
            std::process::exit(if result.is_ok() { 0 } else { 1 });
        }
    }
}
