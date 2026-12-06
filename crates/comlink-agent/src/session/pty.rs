//! Where a pane's bytes come from.
//!
//! The pane actor talks to a [`PtyBackend`] for control (resize, signals)
//! and receives output and exit as [`PtyEvent`]s on a channel. Input goes
//! through an [`InputSender`] that never blocks. [`LocalPty`] runs the
//! program on a PTY owned by this process.

use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use anyhow::Context;
use bytes::Bytes;
use comlink_proto::clamp_size;
use nix::sys::signal::{Signal, killpg};
use nix::unistd::{Pid, getpgrp, getsid};
use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use tokio::sync::mpsc;

/// What to run in a new pane.
#[derive(Debug, Clone)]
pub struct SpawnSpec {
    pub session_id: String,
    pub pane_id: String,
    pub cols: u16,
    pub rows: u16,
    /// Program and arguments; `None` runs the shell.
    pub command: Option<Vec<String>>,
    pub env: Vec<(String, String)>,
    /// Working directory; `None` (or one that does not exist): `$HOME`.
    pub cwd: Option<PathBuf>,
    /// `$COMLINK_PANE_TOKEN` (DESIGN.md §5.7).
    pub token: String,
}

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
    /// Send `sig` to every process group of the pane.
    fn signal(&mut self, sig: Signal);
    /// Leader of the terminal's foreground process group, if known.
    fn foreground_pid(&self) -> Option<i32> {
        None
    }
}

/// Stands in for the PTY of a pane restored as exited: there is nothing to
/// resize or signal.
pub struct NoPty;

impl PtyBackend for NoPty {
    fn resize(&mut self, _: u16, _: u16) -> std::io::Result<()> {
        Ok(())
    }
    fn signal(&mut self, _: Signal) {}
}

/// Working directory of process `pid`, where the platform tells
/// (DESIGN.md §5.6.2).
pub fn process_cwd(pid: i32) -> Option<PathBuf> {
    // ponytail: Linux only; macOS needs proc_pidinfo(PROC_PIDVNODEPATHINFO).
    if cfg!(target_os = "linux") {
        std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
    } else {
        None
    }
}

/// Name of the program `pid` runs, for a pane tab: like tmux, the last path
/// component of `argv[0]` without a login shell's leading `-`, else the
/// kernel's name for it. `None` where the platform does not tell.
pub fn process_name(pid: i32) -> Option<String> {
    // ponytail: Linux only; macOS needs proc_name() / sysctl(KERN_PROCARGS2).
    if !cfg!(target_os = "linux") {
        return None;
    }
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    let argv0 = cmdline.split(|&b| b == 0).next().unwrap_or_default();
    command_name(argv0).or_else(|| {
        let comm = std::fs::read(format!("/proc/{pid}/comm")).ok()?;
        command_name(&comm)
    })
}

/// `argv0` reduced to a program name: last path component, leading `-`
/// removed, control characters removed, at most `MAX_COMMAND_CHARS`.
fn command_name(argv0: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(argv0);
    let base = text.trim().rsplit('/').next().unwrap_or_default();
    let base = base.strip_prefix('-').unwrap_or(base);
    let name: String = base
        .chars()
        .filter(|c| !c.is_control())
        .take(comlink_proto::MAX_COMMAND_CHARS)
        .collect();
    let name = name.trim();
    (!name.is_empty()).then(|| name.to_string())
}

/// Whether `pid` is alive and in the session led by `leader` (a process of
/// that pane).
pub fn in_session(pid: i32, leader: i32) -> bool {
    getsid(Some(Pid::from_raw(pid))).is_ok_and(|sid| sid.as_raw() == leader)
}

/// 128 random bits, hex encoded.
pub fn random_token() -> std::io::Result<String> {
    let mut buf = [0u8; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut buf)?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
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

impl LocalPty {
    pub fn pid(&self) -> Option<i32> {
        self.pid
    }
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
    pub fn spawn(req: &SpawnSpec, shell: &Path, input_budget: usize) -> anyhow::Result<Spawned> {
        let name = &req.pane_id;
        let (cols, rows) = clamp_size(req.cols, req.rows);
        let pair = native_pty_system()
            .openpty(PtySize {
                rows,
                cols,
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
        match req.cwd.as_ref().filter(|d| d.is_dir()) {
            Some(dir) => cmd.cwd(dir),
            None => {
                if let Some(home) = std::env::var_os("HOME") {
                    cmd.cwd(home);
                }
            }
        }
        for k in CONNECTION_ENV {
            cmd.env_remove(k);
        }
        cmd.env("TERM", "xterm-256color");
        cmd.env("COMLINK_SESSION", &req.session_id);
        cmd.env("COMLINK_PANE", &req.pane_id);
        cmd.env("COMLINK_PANE_TOKEN", &req.token);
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
            .name(format!("pty-w-{name}"))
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
            .name(format!("pty-r-{name}"))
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
            .name(format!("pty-x-{name}"))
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
    fn foreground_pid(&self) -> Option<i32> {
        self.master.process_group_leader().filter(|&p| p > 0)
    }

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
    fn tokens_are_random_hex() {
        let a = random_token().unwrap();
        assert_eq!(a.len(), 32);
        assert!(a.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(a, random_token().unwrap());
    }

    #[test]
    fn own_process_is_in_its_own_session_only() {
        let me = std::process::id() as i32;
        let sid = getsid(None).unwrap().as_raw();
        assert!(in_session(me, sid));
        assert!(!in_session(me, sid + 1));
    }

    #[test]
    fn command_names_drop_path_and_login_dash() {
        assert_eq!(command_name(b"-zsh").as_deref(), Some("zsh"));
        assert_eq!(command_name(b"/usr/bin/vim").as_deref(), Some("vim"));
        assert_eq!(command_name(b"claude").as_deref(), Some("claude"));
        assert_eq!(command_name(b"bad\x1b]0;x\x07").as_deref(), Some("bad]0;x"));
        assert_eq!(command_name(b"").as_deref(), None);
        assert_eq!(command_name(b"/").as_deref(), None);
        let long = "a".repeat(100);
        assert_eq!(
            command_name(long.as_bytes()).unwrap().len(),
            comlink_proto::MAX_COMMAND_CHARS
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn own_process_has_a_name() {
        assert!(process_name(std::process::id() as i32).is_some());
    }

    #[test]
    fn oversized_input_is_rejected() {
        let (tx, _rx) = input_channel(4);
        assert_eq!(tx.send(Bytes::from_static(b"12345")), Err(InputError::Full));
        assert_eq!(tx.pending(), 0);
    }
}
