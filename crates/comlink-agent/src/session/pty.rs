//! Where a session's bytes come from (DESIGN.md §5.6).
//!
//! The session actor talks to a [`PtyBackend`] for control (resize, signals)
//! and receives output and exit as [`PtyEvent`]s on a channel. Input goes
//! through an [`InputSender`] that never blocks. [`LocalPty`] runs the
//! program on a PTY owned by this process; a holder-process backend (M4)
//! implements the same interface.

use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use anyhow::Context;
use bytes::Bytes;
use nix::sys::signal::{Signal, killpg};
use nix::unistd::{Pid, getpgrp};
use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use tokio::sync::mpsc;

use super::SpawnRequest;

const READ_CHUNK: usize = 8192;
/// Output events queued between the reader thread and the actor. When full,
/// the reader stops reading and the program blocks on write, as with a slow
/// terminal.
const EVENT_QUEUE: usize = 64;

/// Variables tied to the SSH connection that started the daemon. In sessions
/// created later, from other connections, they are wrong at best; the agent
/// socket would let every session use the keys forwarded by whichever
/// connection happened to start the daemon (#6). A client can still pass
/// such a variable explicitly in `CreateSession.env`.
pub const CONNECTION_ENV: &[&str] = &[
    "SSH_AUTH_SOCK",
    "SSH_CONNECTION",
    "SSH_CLIENT",
    "SSH_TTY",
    "SSH_ORIGINAL_COMMAND",
    "DISPLAY",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PtyEvent {
    Output(Bytes),
    /// The PTY reports end of file: no more output will arrive.
    Eof,
    /// The session's main process has exited.
    ChildExited(Option<u32>),
}

/// Control interface of a running program.
pub trait PtyBackend: Send + 'static {
    fn resize(&mut self, cols: u16, rows: u16) -> std::io::Result<()>;
    /// Send `sig` to every process group of the session.
    fn signal(&mut self, sig: Signal);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InputError {
    #[error("input buffer full: the program is not reading its input")]
    Full,
    #[error("the session's input is closed")]
    Closed,
}

/// Non-blocking input path with a byte budget.
///
/// Bytes that the program has not consumed yet count against the budget;
/// `send` fails with [`InputError::Full`] instead of waiting, so a program
/// that stops reading cannot stall the client connection.
#[derive(Clone)]
pub struct InputSender {
    tx: mpsc::UnboundedSender<Bytes>,
    pending: Arc<AtomicUsize>,
    closed: Arc<AtomicBool>,
    budget: usize,
}

/// Consumer side of an [`InputSender`].
pub struct InputReceiver {
    rx: mpsc::UnboundedReceiver<Bytes>,
    pending: Arc<AtomicUsize>,
    closed: Arc<AtomicBool>,
}

pub fn input_channel(budget: usize) -> (InputSender, InputReceiver) {
    let (tx, rx) = mpsc::unbounded_channel();
    let pending = Arc::new(AtomicUsize::new(0));
    let closed = Arc::new(AtomicBool::new(false));
    (
        InputSender {
            tx,
            pending: Arc::clone(&pending),
            closed: Arc::clone(&closed),
            budget,
        },
        InputReceiver {
            rx,
            pending,
            closed,
        },
    )
}

impl InputSender {
    pub fn send(&self, bytes: Bytes) -> Result<(), InputError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(InputError::Closed);
        }
        let len = bytes.len();
        let mut cur = self.pending.load(Ordering::Acquire);
        loop {
            if cur.saturating_add(len) > self.budget {
                return Err(InputError::Full);
            }
            match self.pending.compare_exchange_weak(
                cur,
                cur + len,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(now) => cur = now,
            }
        }
        if self.tx.send(bytes).is_err() {
            self.pending.fetch_sub(len, Ordering::AcqRel);
            return Err(InputError::Closed);
        }
        Ok(())
    }

    /// Bytes accepted but not yet consumed.
    pub fn pending(&self) -> usize {
        self.pending.load(Ordering::Acquire)
    }
}

impl InputReceiver {
    /// Next chunk, blocking the calling (non-async) thread.
    pub fn blocking_recv(&mut self) -> Option<Bytes> {
        self.rx.blocking_recv()
    }

    pub async fn recv(&mut self) -> Option<Bytes> {
        self.rx.recv().await
    }

    /// Mark `n` bytes as consumed.
    pub fn consumed(&self, n: usize) {
        self.pending.fetch_sub(n, Ordering::AcqRel);
    }
}

impl Drop for InputReceiver {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
    }
}

/// A program running on a PTY owned by this process.
pub struct LocalPty {
    master: Box<dyn MasterPty + Send>,
    /// PID of the session leader (the program we started).
    pid: Option<i32>,
}

/// Everything [`LocalPty::spawn`] produces.
pub struct Spawned {
    pub pty: LocalPty,
    pub events: mpsc::Receiver<PtyEvent>,
    pub input: InputSender,
}

impl LocalPty {
    /// Start `req` (or `shell`) on a new PTY. Blocking: call it outside the
    /// async runtime's worker threads (`spawn_blocking`).
    pub fn spawn(
        session_id: &str,
        req: &SpawnRequest,
        shell: &Path,
        input_budget: usize,
    ) -> anyhow::Result<Spawned> {
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: req.rows.max(1),
                cols: req.cols.max(1),
                pixel_width: 0,
                pixel_height: 0,
            })
            .context("openpty")?;

        let mut cmd = match req.command.as_deref() {
            Some([prog, args @ ..]) => {
                let mut c = CommandBuilder::new(prog);
                c.args(args);
                c
            }
            Some([]) => anyhow::bail!("empty command"),
            None => CommandBuilder::new(shell),
        };
        if let Some(home) = std::env::var_os("HOME") {
            cmd.cwd(home);
        }
        for k in CONNECTION_ENV {
            cmd.env_remove(k);
        }
        cmd.env("TERM", "xterm-256color");
        cmd.env("COMLINK_SESSION", session_id);
        for (k, v) in &req.env {
            cmd.env(k, v);
        }

        let mut child = pair.slave.spawn_command(cmd).context("spawn")?;
        drop(pair.slave);
        let pid = child.process_id().and_then(|p| i32::try_from(p).ok());
        let mut reader = pair.master.try_clone_reader().context("pty reader")?;
        let mut writer = pair.master.take_writer().context("pty writer")?;
        let (ev_tx, ev_rx) = mpsc::channel(EVENT_QUEUE);
        let (input, mut input_rx) = input_channel(input_budget);

        // Writer: blocking writes; exits when the input sender is dropped or
        // the PTY is gone.
        std::thread::Builder::new()
            .name(format!("pty-w-{session_id}"))
            .spawn(move || {
                while let Some(bytes) = input_rx.blocking_recv() {
                    let ok = writer.write_all(&bytes).and_then(|_| writer.flush());
                    input_rx.consumed(bytes.len());
                    if ok.is_err() {
                        break;
                    }
                }
            })
            .context("spawn writer thread")?;

        // Reader: until EOF, attached or not.
        let tx = ev_tx.clone();
        std::thread::Builder::new()
            .name(format!("pty-r-{session_id}"))
            .spawn(move || {
                let mut buf = vec![0u8; READ_CHUNK];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => {
                            let chunk = Bytes::copy_from_slice(&buf[..n]);
                            if tx.blocking_send(PtyEvent::Output(chunk)).is_err() {
                                return;
                            }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
                let _ = tx.blocking_send(PtyEvent::Eof);
            })
            .context("spawn reader thread")?;

        // Waiter: reaps the main process.
        std::thread::Builder::new()
            .name(format!("pty-x-{session_id}"))
            .spawn(move || {
                let code = child.wait().ok().map(|st| st.exit_code());
                let _ = ev_tx.blocking_send(PtyEvent::ChildExited(code));
            })
            .context("spawn waiter thread")?;

        Ok(Spawned {
            pty: LocalPty {
                master: pair.master,
                pid,
            },
            events: ev_rx,
            input,
        })
    }
}

impl PtyBackend for LocalPty {
    fn resize(&mut self, cols: u16, rows: u16) -> std::io::Result<()> {
        self.master
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(std::io::Error::other)
    }

    fn signal(&mut self, sig: Signal) {
        let mut groups = BTreeSet::new();
        // The program is a session leader (setsid), so its PID is also the
        // ID of its process group and of its session.
        if let Some(pid) = self.pid {
            groups.insert(pid);
            #[cfg(target_os = "linux")]
            groups.extend(linux::session_process_groups(pid));
        }
        // Foreground job of the terminal (covers platforms without /proc).
        if let Some(fg) = self.master.process_group_leader() {
            groups.insert(fg);
        }
        let own = getpgrp().as_raw();
        for g in groups {
            // Never signal init, "every process" or our own group.
            if g <= 1 || g == own {
                continue;
            }
            if let Err(e) = killpg(Pid::from_raw(g), sig) {
                tracing::debug!(pgid = g, ?sig, error = %e, "killpg failed");
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod linux {
    /// Process groups of all processes whose session ID is `sid`, from
    /// `/proc/<pid>/stat`. Includes background jobs that a job-control shell
    /// moved into their own groups.
    pub fn session_process_groups(sid: i32) -> Vec<i32> {
        let mut out = Vec::new();
        let Ok(dir) = std::fs::read_dir("/proc") else {
            return out;
        };
        for entry in dir.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if !name.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
                continue;
            };
            if let Some((pgrp, session)) = parse_stat(&stat)
                && session == sid
            {
                out.push(pgrp);
            }
        }
        out
    }

    /// `(pgrp, session)` from a `/proc/<pid>/stat` line. The command name
    /// is in parentheses and may contain spaces or ')', so parse after the
    /// last ')'.
    pub fn parse_stat(stat: &str) -> Option<(i32, i32)> {
        let rest = &stat[stat.rfind(')')? + 1..];
        let mut f = rest.split_whitespace();
        let _state = f.next()?;
        let _ppid = f.next()?;
        let pgrp = f.next()?.parse().ok()?;
        let session = f.next()?.parse().ok()?;
        Some((pgrp, session))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn parses_stat_with_odd_command_names() {
            let line = "4246 (sh) S 1 4246 4246 34816 4246 4194560 0 0";
            assert_eq!(parse_stat(line), Some((4246, 4246)));
            let line = "77 (a) b (c)) R 5 70 60 0 -1";
            assert_eq!(parse_stat(line), Some((70, 60)));
            assert_eq!(parse_stat("garbage"), None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_budget_rejects_instead_of_blocking() {
        let (tx, mut rx) = input_channel(10);
        tx.send(Bytes::from_static(b"12345678")).unwrap();
        assert_eq!(tx.send(Bytes::from_static(b"abc")), Err(InputError::Full));
        assert_eq!(tx.pending(), 8);
        let got = rx.blocking_recv().unwrap();
        rx.consumed(got.len());
        tx.send(Bytes::from_static(b"abc")).unwrap();
        drop(rx);
        assert_eq!(tx.send(Bytes::from_static(b"x")), Err(InputError::Closed));
    }

    #[test]
    fn oversized_input_is_rejected() {
        let (tx, _rx) = input_channel(4);
        assert_eq!(tx.send(Bytes::from_static(b"12345")), Err(InputError::Full));
        assert_eq!(tx.pending(), 0);
    }
}
