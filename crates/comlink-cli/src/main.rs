//! Desktop CLI client (DESIGN.md §13).

mod endpoint;

use std::io::{Read, Write};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use comlink_core::proto::{ExitInfo, SplitDirection};
use comlink_core::session::SessionEvent;
use comlink_core::{HostClient, HostConfig, HostEvent, TerminalMode};
use crossterm::terminal;
use endpoint::EndpointArgs;

/// Detach key: Ctrl-]
const DETACH_KEY: u8 = 0x1d;
const CLIENT_NAME: &str = concat!("comlink-cli/", env!("CARGO_PKG_VERSION"));

#[derive(Debug, Parser)]
#[command(version, about = "comlink command-line client")]
struct Args {
    #[command(flatten)]
    endpoint: EndpointArgs,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Debug, Subcommand)]
enum Cmd {
    /// List sessions and their panes.
    #[command(alias = "ls")]
    List,
    /// Create a session and attach to it.
    New {
        #[arg(long)]
        name: Option<String>,
        /// Create only; do not attach.
        #[arg(long, short)]
        detached: bool,
        /// Program and arguments to run instead of the default shell.
        #[arg(last = true)]
        command: Vec<String>,
    },
    /// Attach to a session's active pane, or to --pane (detach with Ctrl-]).
    Attach {
        session_id: String,
        #[arg(long)]
        pane: Option<String>,
    },
    /// Add a window to a session and attach to it.
    NewWindow {
        session_id: String,
        #[arg(long)]
        name: Option<String>,
        /// Create only; print the new pane's ID.
        #[arg(long, short)]
        detached: bool,
        /// Program and arguments to run instead of the default shell.
        #[arg(last = true)]
        command: Vec<String>,
    },
    /// Split a pane (new pane on the right, or below with --down) and attach
    /// to the new pane.
    Split {
        pane_id: String,
        #[arg(long)]
        down: bool,
        /// Create only; print the new pane's ID.
        #[arg(long, short)]
        detached: bool,
        /// Program and arguments to run instead of the default shell.
        #[arg(last = true)]
        command: Vec<String>,
    },
    /// Kill a session, or remove an exited one.
    Kill { session_id: String },
    /// Kill a pane, or remove an exited one.
    KillPane { pane_id: String },
}

fn status(exited: &Option<ExitInfo>) -> String {
    match exited {
        Some(e) => format!(
            "exited ({})",
            e.exit_code.map_or("?".into(), |c| c.to_string())
        ),
        None => "running".into(),
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    // One connection for the whole command. Unknown host keys are confirmed
    // interactively on the first connect, before any raw-mode attach.
    let endpoint = args.endpoint.build(true)?;
    let target = format!("{endpoint:?}");
    let (host, mut host_events) = HostClient::spawn(HostConfig {
        endpoint,
        client_name: CLIENT_NAME.into(),
    });
    match host_events.recv().await {
        Some(HostEvent::Connected(_)) => {}
        Some(HostEvent::Disconnected { reason, .. }) => bail!("connect to {target}: {reason}"),
        Some(HostEvent::Fatal(msg)) => bail!("connect to {target}: {msg}"),
        None => bail!("connect to {target}: host task ended"),
    }
    // Later connection events are reported per session.
    drop(host_events);

    match args.cmd {
        Cmd::List => {
            let sessions = host.list_sessions().await?;
            println!(
                "{:<6} {:<16} {:>9} {:>8}  STATUS",
                "ID", "NAME", "SIZE", "CLIENTS"
            );
            for s in sessions {
                println!(
                    "{:<6} {:<16} {:>9} {:>8}  {}",
                    s.id,
                    s.name.as_deref().unwrap_or("-"),
                    format!("{}x{}", s.cols, s.rows),
                    s.attached_clients,
                    status(&s.exited)
                );
                let active = s.active_pane();
                for w in &s.windows {
                    for id in w.layout.panes() {
                        let Some(p) = s.pane(id) else { continue };
                        let mark = if Some(id) == active { "*" } else { " " };
                        println!(
                            "  {mark}pane {:<4} {:<12} {:>9} {:>8}  {}",
                            p.id,
                            format!("window {}", w.name.as_deref().unwrap_or(&w.id)),
                            format!("{}x{}", p.cols, p.rows),
                            p.attached_clients,
                            status(&p.exited)
                        );
                    }
                }
            }
        }
        Cmd::New {
            name,
            detached,
            command,
        } => {
            let (cols, rows) = term_size();
            let command = (!command.is_empty()).then_some(command);
            let s = host.create_session(name, cols, rows, command).await?;
            if detached {
                println!("{}", s.id);
            } else {
                attach(&host, s.id, None).await?;
            }
        }
        Cmd::Attach { session_id, pane } => {
            // Fail before entering raw mode if there is no such session.
            let sessions = host.list_sessions().await?;
            let Some(s) = sessions.iter().find(|s| s.id == session_id) else {
                bail!("no session {session_id}");
            };
            if let Some(p) = &pane
                && s.pane(p).is_none()
            {
                bail!("no pane {p} in session {session_id}");
            }
            attach(&host, session_id, pane).await?
        }
        Cmd::NewWindow {
            session_id,
            name,
            detached,
            command,
        } => {
            let (cols, rows) = term_size();
            let command = (!command.is_empty()).then_some(command);
            let (s, pane) = host
                .create_window(&session_id, name, cols, rows, command)
                .await?;
            if detached {
                println!("{pane}");
            } else {
                attach(&host, s.id, Some(pane)).await?;
            }
        }
        Cmd::Split {
            pane_id,
            down,
            detached,
            command,
        } => {
            let (cols, rows) = term_size();
            let command = (!command.is_empty()).then_some(command);
            let direction = if down {
                SplitDirection::Down
            } else {
                SplitDirection::Right
            };
            let (s, pane) = host
                .split_pane(&pane_id, direction, cols, rows, command)
                .await?;
            if detached {
                println!("{pane}");
            } else {
                attach(&host, s.id, Some(pane)).await?;
            }
        }
        Cmd::Kill { session_id } => host.kill_session(&session_id).await?,
        Cmd::KillPane { pane_id } => host.kill_pane(&pane_id).await?,
    }
    Ok(())
}

/// Local terminal size; 80x24 if unknown or reported as zero.
fn term_size() -> (u16, u16) {
    match terminal::size() {
        Ok((c, r)) if c > 0 && r > 0 => (c, r),
        _ => (80, 24),
    }
}

/// Restores the local terminal on drop.
struct RawGuard;

impl RawGuard {
    fn enable() -> Result<Self> {
        terminal::enable_raw_mode().context("enable raw mode")?;
        Ok(RawGuard)
    }
}

impl Drop for RawGuard {
    fn drop(&mut self) {
        let mut out = std::io::stdout();
        // Leave alternate screen, reset cursor keys / bracketed paste / attrs.
        let _ = out.write_all(b"\x1b[?1049l\x1b[?1l\x1b[?2004l\x1b[?25h\x1b[0m\x1b]0;\x07");
        let _ = out.flush();
        let _ = terminal::disable_raw_mode();
    }
}

fn set_title(out: &mut impl Write, title: &str) {
    let _ = write!(out, "\x1b]0;{title}\x07");
}

async fn attach(host: &HostClient, session_id: String, pane: Option<String>) -> Result<()> {
    let (cols, rows) = term_size();
    // The local terminal renders; no client-side emulation needed.
    let (handle, mut events) =
        host.attach_pane(session_id.clone(), pane, cols, rows, TerminalMode::Raw);

    let guard = RawGuard::enable()?;

    // stdin -> session. Blocking read on a dedicated thread.
    let (stdin_tx, mut stdin_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        let mut buf = [0u8; 4096];
        loop {
            match stdin.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if stdin_tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });

    let mut winch = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change())
        .context("SIGWINCH handler")?;
    let mut out = std::io::stdout();
    let title = format!("comlink: {session_id}");

    let outcome = loop {
        tokio::select! {
            ev = events.recv() => {
                let Some(ev) = ev else { break "session task ended".to_string() };
                match ev {
                    SessionEvent::Output(b) | SessionEvent::Reset(b) => {
                        out.write_all(&b)?;
                        out.flush()?;
                    }
                    SessionEvent::Connected { .. } => {
                        set_title(&mut out, &title);
                        out.flush()?;
                    }
                    SessionEvent::Disconnected { reason, retry_in } => {
                        set_title(&mut out, &format!(
                            "comlink: {session_id} [offline: {reason}; retry in {:.1}s]",
                            retry_in.as_secs_f32()
                        ));
                        out.flush()?;
                    }
                    SessionEvent::InputDropped(n) => {
                        set_title(&mut out, &format!("comlink: {session_id} [offline; {n} input bytes dropped]"));
                        out.flush()?;
                    }
                    SessionEvent::InputRejected => {
                        set_title(&mut out, &format!("comlink: {session_id} [program is not reading input; input dropped]"));
                        out.flush()?;
                    }
                    SessionEvent::Exited { exit_code } => {
                        break format!("pane exited (code {})", exit_code.map_or("?".into(), |c| c.to_string()));
                    }
                    SessionEvent::Fatal(msg) => break format!("error: {msg}"),
                }
            }
            input = stdin_rx.recv() => {
                let Some(mut bytes) = input else {
                    handle.detach();
                    break "stdin closed; detached".to_string();
                };
                if let Some(pos) = bytes.iter().position(|&b| b == DETACH_KEY) {
                    bytes.truncate(pos);
                    if !bytes.is_empty() {
                        handle.input(bytes);
                    }
                    handle.detach();
                    break format!("detached from session {session_id}");
                }
                handle.input(bytes);
            }
            _ = winch.recv() => {
                let (c, r) = term_size();
                handle.resize(c, r);
            }
        }
    };

    // Give the Detach message a moment to go out.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    drop(guard);
    eprintln!("\r\n[comlink] {outcome}");
    // The stdin thread is blocked in read(); exit without joining it.
    std::process::exit(0);
}
