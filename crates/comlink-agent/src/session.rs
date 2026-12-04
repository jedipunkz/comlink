//! PTY sessions that outlive client connections (DESIGN.md §4.2, §5).

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use comlink_proto::{ExitInfo, SessionId, SessionInfo, Snapshot};
use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};
use tokio::sync::{broadcast, mpsc};

use crate::ring::RingBuffer;
use crate::term::TermModel;

/// Number of output chunks a subscriber may fall behind before it is resynced.
const EVENT_CAPACITY: usize = 256;
const READ_CHUNK: usize = 8192;
const INPUT_QUEUE: usize = 256;
/// Exited sessions are dropped from the list after this long.
const EXITED_RETENTION: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub shell: PathBuf,
    pub scrollback_bytes: usize,
    pub snapshot_scrollback_lines: usize,
    pub max_sessions: usize,
}

#[derive(Debug, Clone)]
pub enum Event {
    Output { offset: u64, bytes: Arc<[u8]> },
    Exited { exit_code: Option<u32> },
}

/// Initial data to send to a client that attaches or resyncs.
#[derive(Debug)]
pub enum Resume {
    /// Replay `bytes` starting at `offset`.
    Incremental {
        offset: u64,
        bytes: Vec<u8>,
    },
    Snapshot(Snapshot),
}

impl Resume {
    /// Offset the client is at after applying this resume.
    pub fn end_offset(&self) -> u64 {
        match self {
            Resume::Incremental { offset, bytes } => offset + bytes.len() as u64,
            Resume::Snapshot(s) => s.offset,
        }
    }
}

pub struct ResumeStart {
    pub resume: Resume,
    pub events: broadcast::Receiver<Event>,
    pub exited: Option<ExitInfo>,
}

struct State {
    ring: RingBuffer,
    term: TermModel,
    last_active: u64,
    attached: u32,
    exited: Option<ExitInfo>,
    exited_at: Option<SystemTime>,
}

pub struct Session {
    pub id: SessionId,
    pub name: Option<String>,
    created_at: u64,
    state: Mutex<State>,
    events: broadcast::Sender<Event>,
    input: mpsc::Sender<Vec<u8>>,
    master: Mutex<Box<dyn MasterPty + Send>>,
    killer: Mutex<Box<dyn ChildKiller + Send + Sync>>,
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // A panic while holding the lock leaves the data usable for our purposes.
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub struct SpawnRequest {
    pub name: Option<String>,
    pub cols: u16,
    pub rows: u16,
    pub command: Option<Vec<String>>,
    pub env: Vec<(String, String)>,
}

impl Session {
    fn spawn(id: SessionId, req: SpawnRequest, cfg: &SessionConfig) -> anyhow::Result<Arc<Self>> {
        let cols = req.cols.max(1);
        let rows = req.rows.max(1);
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
            None => CommandBuilder::new(&cfg.shell),
        };
        if let Some(home) = std::env::var_os("HOME") {
            cmd.cwd(home);
        }
        cmd.env("TERM", "xterm-256color");
        cmd.env("COMLINK_SESSION", &id);
        for (k, v) in &req.env {
            cmd.env(k, v);
        }

        let mut child = pair.slave.spawn_command(cmd).context("spawn")?;
        drop(pair.slave);
        let killer = child.clone_killer();
        let mut reader = pair.master.try_clone_reader().context("pty reader")?;
        let mut writer = pair.master.take_writer().context("pty writer")?;

        let (events, _) = broadcast::channel(EVENT_CAPACITY);
        let (input, mut input_rx) = mpsc::channel::<Vec<u8>>(INPUT_QUEUE);
        let now = now_secs();
        let session = Arc::new(Session {
            id: id.clone(),
            name: req.name,
            created_at: now,
            state: Mutex::new(State {
                ring: RingBuffer::new(cfg.scrollback_bytes),
                term: TermModel::new(cols, rows, cfg.snapshot_scrollback_lines),
                last_active: now,
                attached: 0,
                exited: None,
                exited_at: None,
            }),
            events,
            input,
            master: Mutex::new(pair.master),
            killer: Mutex::new(killer),
        });

        // PTY writer: blocking writes off the async runtime.
        std::thread::Builder::new()
            .name(format!("pty-w-{id}"))
            .spawn(move || {
                while let Some(bytes) = input_rx.blocking_recv() {
                    if writer
                        .write_all(&bytes)
                        .and_then(|_| writer.flush())
                        .is_err()
                    {
                        break;
                    }
                }
            })
            .context("spawn writer thread")?;

        // PTY reader: runs for the lifetime of the process, attached or not.
        let s = Arc::clone(&session);
        std::thread::Builder::new()
            .name(format!("pty-r-{id}"))
            .spawn(move || {
                let mut buf = vec![0u8; READ_CHUNK];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => s.on_output(&buf[..n]),
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
                let exit_code = child.wait().ok().map(|st| st.exit_code());
                tracing::info!(session = %s.id, ?exit_code, "session exited");
                let mut st = lock(&s.state);
                st.exited = Some(ExitInfo { exit_code });
                st.exited_at = Some(SystemTime::now());
                let _ = s.events.send(Event::Exited { exit_code });
            })
            .context("spawn reader thread")?;

        Ok(session)
    }

    fn on_output(&self, bytes: &[u8]) {
        let mut st = lock(&self.state);
        let offset = st.ring.end();
        st.ring.push(bytes);
        st.term.process(bytes);
        st.last_active = now_secs();
        // Sent under the lock so that `resume` sees a consistent cut.
        let _ = self.events.send(Event::Output {
            offset,
            bytes: Arc::from(bytes),
        });
    }

    /// Compute the data a client at `last_offset` needs and subscribe to live
    /// events from exactly that point.
    ///
    /// Incremental replay is used if `last_offset` is retained and at most
    /// `max_replay` bytes behind; otherwise a snapshot is produced.
    pub fn resume(&self, last_offset: Option<u64>, max_replay: usize) -> ResumeStart {
        let mut st = lock(&self.state);
        let end = st.ring.end();
        let incremental = last_offset
            .filter(|&o| o <= end && end - o <= max_replay as u64)
            .and_then(|o| st.ring.read_from(o).map(|b| (o, b)));
        let resume = match incremental {
            Some((offset, bytes)) => Resume::Incremental { offset, bytes },
            None => Resume::Snapshot(st.term.snapshot(end)),
        };
        ResumeStart {
            resume,
            events: self.events.subscribe(),
            exited: st.exited.clone(),
        }
    }

    pub fn attach_count_inc(&self) {
        lock(&self.state).attached += 1;
    }

    pub fn attach_count_dec(&self) {
        let mut st = lock(&self.state);
        st.attached = st.attached.saturating_sub(1);
    }

    pub async fn write_input(&self, bytes: Vec<u8>) -> bool {
        lock(&self.state).last_active = now_secs();
        self.input.send(bytes).await.is_ok()
    }

    pub fn resize(&self, cols: u16, rows: u16) -> anyhow::Result<()> {
        let (cols, rows) = (cols.max(1), rows.max(1));
        let mut st = lock(&self.state);
        if st.term.size() == (cols, rows) {
            return Ok(());
        }
        lock(&self.master).resize(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })?;
        st.term.resize(cols, rows);
        Ok(())
    }

    pub fn kill(&self) -> std::io::Result<()> {
        lock(&self.killer).kill()
    }

    pub fn is_exited(&self) -> bool {
        lock(&self.state).exited.is_some()
    }

    pub fn info(&self) -> SessionInfo {
        let st = lock(&self.state);
        let (cols, rows) = st.term.size();
        SessionInfo {
            id: self.id.clone(),
            name: self.name.clone(),
            created_at: self.created_at,
            last_active: st.last_active,
            cols,
            rows,
            attached_clients: st.attached,
            exited: st.exited.clone(),
        }
    }

    fn expired(&self, now: SystemTime) -> bool {
        lock(&self.state)
            .exited_at
            .and_then(|t| now.duration_since(t).ok())
            .is_some_and(|d| d >= EXITED_RETENTION)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ManagerError {
    #[error("session limit reached ({0})")]
    TooManySessions(usize),
    #[error("spawn failed: {0:#}")]
    Spawn(anyhow::Error),
}

pub struct SessionManager {
    cfg: SessionConfig,
    sessions: Mutex<HashMap<SessionId, Arc<Session>>>,
    next_id: AtomicU64,
}

impl SessionManager {
    pub fn new(cfg: SessionConfig) -> Self {
        Self {
            cfg,
            sessions: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
        }
    }

    pub fn create(&self, req: SpawnRequest) -> Result<Arc<Session>, ManagerError> {
        let mut sessions = lock(&self.sessions);
        if sessions.len() >= self.cfg.max_sessions {
            return Err(ManagerError::TooManySessions(self.cfg.max_sessions));
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed).to_string();
        let session = Session::spawn(id.clone(), req, &self.cfg).map_err(ManagerError::Spawn)?;
        sessions.insert(id, Arc::clone(&session));
        tracing::info!(session = %session.id, "session created");
        Ok(session)
    }

    pub fn get(&self, id: &str) -> Option<Arc<Session>> {
        lock(&self.sessions).get(id).cloned()
    }

    pub fn remove(&self, id: &str) -> Option<Arc<Session>> {
        lock(&self.sessions).remove(id)
    }

    pub fn list(&self) -> Vec<SessionInfo> {
        let now = SystemTime::now();
        let mut sessions = lock(&self.sessions);
        sessions.retain(|_, s| !s.expired(now));
        let mut list: Vec<_> = sessions.values().map(|s| s.info()).collect();
        list.sort_by_key(|i| (i.created_at, i.id.parse::<u64>().unwrap_or(u64::MAX)));
        list
    }
}
