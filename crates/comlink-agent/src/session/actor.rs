//! One task per pane that owns its state (DESIGN.md §4.2, §5).
//!
//! The actor is the only code that touches a pane's [`PaneCore`] and
//! [`PtyBackend`]. Everything else holds a cheap [`PaneHandle`] and talks
//! to it with messages, so no lock is held while PTY output is processed,
//! snapshots are built or clients are slow.
//!
//! Each attached client is a subscriber with a bounded queue. The actor never
//! waits for a subscriber: when a queue is full the subscriber is marked
//! stale, stops receiving live output, and is resynced (replay or snapshot)
//! once its queue has drained.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use bytes::Bytes;
use comlink_proto::{ExitInfo, PaneId, ResumeMode};
use nix::sys::signal::Signal;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, sleep_until};

use super::core::{PaneCore, Resume};
use super::now_secs;
use super::pty::{
    InputError, InputSender, PtyBackend, PtyEvent, in_session, process_cwd, process_name,
};
use crate::state::SavedPane;
use crate::term::ResumeRequest;

/// Events queued per subscriber before it is marked stale.
pub const SUB_QUEUE: usize = 256;
/// A stale subscriber further behind than this gets a snapshot instead of a
/// replay (DESIGN.md §5.3).
const LAG_REPLAY_LIMIT: usize = 1 << 20;
/// How often stale subscribers are checked for room.
const RESYNC_TICK: Duration = Duration::from_millis(50);
/// After the main process exits, wait this long for the rest of its output.
const EOF_GRACE: Duration = Duration::from_millis(500);
/// Kill escalation: SIGHUP, then SIGTERM after `KILL_TERM_AFTER`, then
/// SIGKILL after `KILL_KILL_AFTER`, then give up after `KILL_GIVE_UP`.
pub const KILL_TERM_AFTER: Duration = Duration::from_secs(3);
pub const KILL_KILL_AFTER: Duration = Duration::from_secs(2);
const KILL_GIVE_UP: Duration = Duration::from_secs(2);
const CMD_QUEUE: usize = 64;

/// What a subscriber receives, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubEvent {
    /// Bring the client to the current offset (first event, and after lag).
    Resume(Resume),
    Output {
        offset: u64,
        bytes: Bytes,
    },
    /// Last event.
    Exited {
        exit_code: Option<u32>,
    },
}

/// A live subscription. Dropping `events` detaches.
pub struct Attachment {
    pub mode: ResumeMode,
    pub events: mpsc::Receiver<SubEvent>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("pane task has stopped")]
pub struct Gone;

enum Cmd {
    Attach {
        last_offset: Option<u64>,
        cols: u16,
        rows: u16,
        reply: oneshot::Sender<Attachment>,
    },
    Resize {
        cols: u16,
        rows: u16,
    },
    Kill {
        reply: oneshot::Sender<()>,
    },
    Info {
        reply: oneshot::Sender<PaneStatus>,
    },
    /// Name of the foreground program; `None` once exited.
    Command {
        reply: oneshot::Sender<Option<String>>,
    },
    /// State to save; `None` if nothing changed since the last save and
    /// `force` is false.
    Save {
        force: bool,
        reply: oneshot::Sender<Option<SavedPane>>,
    },
}

/// What a pane reports about itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneStatus {
    pub cols: u16,
    pub rows: u16,
    pub attached_clients: u32,
    pub last_active: u64,
    pub exited: Option<ExitInfo>,
}

/// Values readable without a round trip to the actor.
#[derive(Default)]
struct Status {
    last_active: AtomicU64,
    exited: AtomicBool,
    /// Unix seconds; 0 while running.
    exited_at: AtomicU64,
}

struct Inner {
    id: PaneId,
    /// Main process (session leader of the PTY).
    pid: Option<i32>,
    cmd: mpsc::Sender<Cmd>,
    input: InputSender,
    status: Arc<Status>,
}

/// Cheap, cloneable reference to a pane. The actor stops when the last
/// handle is dropped.
#[derive(Clone)]
pub struct PaneHandle {
    inner: Arc<Inner>,
}

impl PaneHandle {
    pub fn id(&self) -> &PaneId {
        &self.inner.id
    }

    /// Working directory of the main process, where known.
    pub fn cwd(&self) -> Option<std::path::PathBuf> {
        self.inner.pid.and_then(process_cwd)
    }

    pub fn is_exited(&self) -> bool {
        self.inner.status.exited.load(Ordering::Acquire)
    }

    /// Unix seconds at which the pane exited.
    pub fn exited_at(&self) -> Option<u64> {
        match self.inner.status.exited_at.load(Ordering::Acquire) {
            0 => None,
            t => Some(t),
        }
    }

    /// Queue input for the program. Never waits.
    pub fn write_input(&self, bytes: Bytes) -> Result<(), InputError> {
        if self.is_exited() {
            return Err(InputError::Closed);
        }
        self.inner
            .status
            .last_active
            .store(now_secs(), Ordering::Relaxed);
        self.inner.input.send(bytes)
    }

    async fn call<T>(&self, make: impl FnOnce(oneshot::Sender<T>) -> Cmd) -> Result<T, Gone> {
        let (tx, rx) = oneshot::channel();
        self.inner.cmd.send(make(tx)).await.map_err(|_| Gone)?;
        rx.await.map_err(|_| Gone)
    }

    /// Subscribe from `last_offset` (see [`PaneCore::resume`]), resizing
    /// the pane to the client's size first.
    pub async fn attach(
        &self,
        last_offset: Option<u64>,
        cols: u16,
        rows: u16,
    ) -> Result<Attachment, Gone> {
        self.call(|reply| Cmd::Attach {
            last_offset,
            cols,
            rows,
            reply,
        })
        .await
    }

    pub async fn resize(&self, cols: u16, rows: u16) -> Result<(), Gone> {
        self.inner
            .cmd
            .send(Cmd::Resize { cols, rows })
            .await
            .map_err(|_| Gone)
    }

    /// Terminate every process of the pane, escalating from SIGHUP to
    /// SIGKILL. Resolves once the pane has exited (or escalation gave up).
    pub async fn kill(&self) -> Result<(), Gone> {
        self.call(|reply| Cmd::Kill { reply }).await
    }

    pub async fn info(&self) -> Result<PaneStatus, Gone> {
        self.call(|reply| Cmd::Info { reply }).await
    }

    /// Name of the program in the pane's foreground (DESIGN.md §4.4).
    pub async fn command(&self) -> Result<Option<String>, Gone> {
        self.call(|reply| Cmd::Command { reply }).await
    }

    /// The pane's state for saving (DESIGN.md §5.6.2), or `None` if it has
    /// not changed since the last call and `force` is false.
    pub async fn save(&self, force: bool) -> Result<Option<SavedPane>, Gone> {
        self.call(|reply| Cmd::Save { force, reply }).await
    }
}

/// Pane metadata fixed at creation.
pub struct Meta {
    pub id: PaneId,
    /// Unix seconds.
    pub created_at: u64,
    /// Main process, if one was started.
    pub pid: Option<i32>,
    /// Set for a pane restored as exited: the saved exit and its time.
    pub exited: Option<(ExitInfo, u64)>,
}

/// Start the actor on the current tokio runtime.
pub fn start(
    meta: Meta,
    core: PaneCore,
    pty: Box<dyn PtyBackend>,
    events: mpsc::Receiver<PtyEvent>,
    input: InputSender,
) -> PaneHandle {
    let (cmd_tx, cmd_rx) = mpsc::channel(CMD_QUEUE);
    let status = Arc::new(Status::default());
    status.last_active.store(meta.created_at, Ordering::Relaxed);
    let mut exited = None;
    let mut child_exit = None;
    if let Some((exit, at)) = meta.exited.clone() {
        status.exited_at.store(at.max(1), Ordering::Release);
        status.exited.store(true, Ordering::Release);
        child_exit = Some((exit.exit_code, Instant::now()));
        exited = Some(exit);
    }
    let handle = PaneHandle {
        inner: Arc::new(Inner {
            id: meta.id.clone(),
            pid: meta.pid,
            cmd: cmd_tx,
            input: input.clone(),
            status: Arc::clone(&status),
        }),
    };
    let actor = Actor {
        meta,
        core,
        pty,
        status,
        subs: Vec::new(),
        exited,
        child_exit,
        eof: false,
        kill: None,
        resume: None,
        dirty: true,
        input,
    };
    tokio::spawn(actor.run(cmd_rx, events));
    handle
}

struct Sub {
    tx: mpsc::Sender<SubEvent>,
    /// Offset the client has (or will have once its queue is drained).
    next: u64,
    /// Missed live output; needs a resume.
    stale: bool,
    /// Exit not delivered yet because the queue was full.
    exit_pending: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KillStage {
    Hup,
    Term,
    Kill,
}

struct KillState {
    stage: KillStage,
    deadline: Instant,
    waiters: Vec<oneshot::Sender<()>>,
}

struct Actor {
    meta: Meta,
    core: PaneCore,
    pty: Box<dyn PtyBackend>,
    status: Arc<Status>,
    subs: Vec<Sub>,
    exited: Option<ExitInfo>,
    /// Exit code of the main process and when to stop waiting for EOF.
    child_exit: Option<(Option<u32>, Instant)>,
    eof: bool,
    kill: Option<KillState>,
    /// Latest resume registration (DESIGN.md §5.7).
    resume: Option<ResumeRequest>,
    /// Changed since the last save.
    dirty: bool,
    /// The program's input, for answers to terminal queries.
    input: InputSender,
}

impl Actor {
    async fn run(mut self, mut cmds: mpsc::Receiver<Cmd>, mut pty: mpsc::Receiver<PtyEvent>) {
        let mut pty_open = true;
        loop {
            let deadline = self.next_deadline();
            tokio::select! {
                cmd = cmds.recv() => match cmd {
                    Some(cmd) => self.on_cmd(cmd),
                    None => break,
                },
                ev = pty.recv(), if pty_open => match ev {
                    Some(ev) => self.on_pty(ev),
                    None => {
                        // All producers are gone: no more output, and the
                        // waiter has reported (or will never report) exit.
                        pty_open = false;
                        self.eof = true;
                        if self.child_exit.is_none() {
                            self.child_exit = Some((None, Instant::now()));
                        }
                        self.maybe_finish();
                    }
                },
                _ = sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {
                    self.on_tick();
                }
            }
        }
        tracing::debug!(pane = %self.meta.id, "pane task stopped");
    }

    fn next_deadline(&self) -> Option<Instant> {
        let mut d: Option<Instant> = None;
        let mut take = |t: Instant| d = Some(d.map_or(t, |c| c.min(t)));
        if self.exited.is_none()
            && let Some((_, grace)) = self.child_exit
        {
            take(grace);
        }
        if let Some(k) = &self.kill {
            take(k.deadline);
        }
        if self.subs.iter().any(|s| s.stale || s.exit_pending) {
            take(Instant::now() + RESYNC_TICK);
        }
        d
    }

    fn on_cmd(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Attach {
                last_offset,
                cols,
                rows,
                reply,
            } => {
                let attachment = self.attach(last_offset, cols, rows);
                let _ = reply.send(attachment);
            }
            Cmd::Resize { cols, rows } => self.resize(cols, rows),
            Cmd::Kill { reply } => self.start_kill(reply),
            Cmd::Info { reply } => {
                let _ = reply.send(self.info());
            }
            Cmd::Command { reply } => {
                let name = if self.exited.is_some() {
                    None
                } else {
                    self.pty
                        .foreground_pid()
                        .or(self.meta.pid)
                        .and_then(process_name)
                };
                let _ = reply.send(name);
            }
            Cmd::Save { force, reply } => {
                let saved = (force || self.dirty).then(|| self.saved());
                self.dirty = false;
                let _ = reply.send(saved);
            }
        }
    }

    /// The resume command and its working directory, if the process that
    /// registered it still runs in this pane.
    fn valid_resume(&self) -> Option<(&str, Option<std::path::PathBuf>)> {
        let r = self.resume.as_ref()?;
        let leader = self.meta.pid?;
        if self.exited.is_some() || !in_session(r.pid, leader) {
            return None;
        }
        Some((&r.command, process_cwd(r.pid)))
    }

    fn saved(&mut self) -> SavedPane {
        use std::os::unix::ffi::OsStrExt;
        let (resume, cwd) = match self.valid_resume() {
            Some((cmd, cwd)) => (Some(cmd.to_string()), cwd),
            None => (None, None),
        };
        let cwd = cwd.or_else(|| {
            self.exited
                .is_none()
                .then(|| self.meta.pid.and_then(process_cwd))
                .flatten()
        });
        let (cols, rows) = self.core.size();
        SavedPane {
            cols,
            rows,
            cwd: cwd.map(|p| p.as_os_str().as_bytes().to_vec()),
            resume,
            exited: self.exited.clone(),
            exited_at: match self.status.exited_at.load(Ordering::Acquire) {
                0 => None,
                t => Some(t),
            },
            screen: self.core.snapshot().data,
        }
    }

    fn on_pty(&mut self, ev: PtyEvent) {
        match ev {
            PtyEvent::Output(bytes) => {
                let offset = self.core.push(&bytes);
                self.dirty = true;
                if let Some(r) = self.core.take_resume() {
                    tracing::debug!(pane = %self.meta.id, pid = r.pid, "resume registration");
                    self.resume = (!r.command.is_empty()).then_some(r);
                }
                let replies = self.core.take_replies();
                if !replies.is_empty()
                    && let Err(e) = self.input.send(Bytes::from(replies))
                {
                    tracing::debug!(pane = %self.meta.id, error = %e, "terminal query not answered");
                }
                self.status.last_active.store(now_secs(), Ordering::Relaxed);
                self.fan_out(offset, &bytes);
            }
            PtyEvent::Eof => {
                self.eof = true;
                self.maybe_finish();
            }
            PtyEvent::ChildExited(code) => {
                self.child_exit = Some((code, Instant::now() + EOF_GRACE));
                self.maybe_finish();
            }
        }
    }

    fn on_tick(&mut self) {
        self.maybe_finish();
        self.escalate_kill();
        self.resync();
    }

    fn attach(&mut self, last_offset: Option<u64>, cols: u16, rows: u16) -> Attachment {
        self.resize(cols, rows);
        let resume = self.core.resume(last_offset, usize::MAX);
        let mode = resume.mode();
        let (tx, rx) = mpsc::channel(SUB_QUEUE);
        let mut sub = Sub {
            next: resume.end_offset(),
            tx,
            stale: false,
            exit_pending: false,
        };
        // The queue is empty, so this cannot fail.
        let _ = sub.tx.try_send(SubEvent::Resume(resume));
        if let Some(exit) = &self.exited {
            deliver_exit(&mut sub, exit.exit_code);
        }
        self.subs.push(sub);
        Attachment { mode, events: rx }
    }

    fn resize(&mut self, cols: u16, rows: u16) {
        if !self.core.resize(cols, rows) || self.exited.is_some() {
            return;
        }
        self.dirty = true;
        let (cols, rows) = self.core.size();
        if let Err(e) = self.pty.resize(cols, rows) {
            tracing::warn!(pane = %self.meta.id, error = %e, "resize failed");
        }
    }

    fn info(&mut self) -> PaneStatus {
        self.subs.retain(|s| !s.tx.is_closed());
        let (cols, rows) = self.core.size();
        PaneStatus {
            cols,
            rows,
            attached_clients: self.subs.len() as u32,
            last_active: self.status.last_active.load(Ordering::Relaxed),
            exited: self.exited.clone(),
        }
    }

    fn fan_out(&mut self, offset: u64, bytes: &Bytes) {
        let end = offset + bytes.len() as u64;
        self.subs.retain(|s| !s.tx.is_closed());
        for s in &mut self.subs {
            if s.stale || end <= s.next {
                continue;
            }
            let skip = s.next.saturating_sub(offset) as usize;
            let ev = SubEvent::Output {
                offset: offset + skip as u64,
                bytes: bytes.slice(skip..),
            };
            match s.tx.try_send(ev) {
                Ok(()) => s.next = end,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    tracing::debug!(pane = %self.meta.id, "subscriber lagging; will resync");
                    s.stale = true;
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {}
            }
        }
    }

    /// Resume stale subscribers whose queue has room again, and retry
    /// pending exit notifications.
    fn resync(&mut self) {
        self.subs.retain(|s| !s.tx.is_closed());
        let exit = self.exited.as_ref().map(|e| e.exit_code);
        for s in &mut self.subs {
            if s.stale && s.tx.capacity() >= SUB_QUEUE / 2 {
                let resume = self.core.resume(Some(s.next), LAG_REPLAY_LIMIT);
                let next = resume.end_offset();
                if s.tx.try_send(SubEvent::Resume(resume)).is_ok() {
                    s.next = next;
                    s.stale = false;
                    if exit.is_some() {
                        s.exit_pending = true;
                    }
                }
            }
            if !s.stale
                && s.exit_pending
                && let Some(code) = exit
            {
                deliver_exit(s, code);
            }
        }
    }

    /// Declare the pane exited once the main process is gone and its
    /// output has been drained (EOF) or the grace period is over.
    fn maybe_finish(&mut self) {
        let Some((code, grace)) = self.child_exit else {
            return;
        };
        if self.exited.is_some() || !(self.eof || Instant::now() >= grace) {
            return;
        }
        tracing::info!(pane = %self.meta.id, exit_code = ?code, "pane exited");
        self.exited = Some(ExitInfo { exit_code: code });
        self.dirty = true;
        self.status.exited_at.store(now_secs(), Ordering::Release);
        self.status.exited.store(true, Ordering::Release);
        for s in &mut self.subs {
            if !s.stale {
                deliver_exit(s, code);
            } else {
                s.exit_pending = true;
            }
        }
        if let Some(k) = self.kill.take() {
            for w in k.waiters {
                let _ = w.send(());
            }
        }
    }

    fn start_kill(&mut self, reply: oneshot::Sender<()>) {
        if self.exited.is_some() {
            let _ = reply.send(());
            return;
        }
        if let Some(k) = &mut self.kill {
            k.waiters.push(reply);
            return;
        }
        tracing::info!(pane = %self.meta.id, "killing pane");
        self.signal(Signal::SIGHUP);
        self.kill = Some(KillState {
            stage: KillStage::Hup,
            deadline: Instant::now() + KILL_TERM_AFTER,
            waiters: vec![reply],
        });
    }

    fn escalate_kill(&mut self) {
        let Some(k) = &mut self.kill else { return };
        if Instant::now() < k.deadline {
            return;
        }
        let (sig, next, wait) = match k.stage {
            KillStage::Hup => (Some(Signal::SIGTERM), KillStage::Term, KILL_KILL_AFTER),
            KillStage::Term => (Some(Signal::SIGKILL), KillStage::Kill, KILL_GIVE_UP),
            KillStage::Kill => (None, KillStage::Kill, Duration::ZERO),
        };
        let Some(sig) = sig else {
            tracing::warn!(pane = %self.meta.id, "pane did not exit after SIGKILL");
            if let Some(k) = self.kill.take() {
                for w in k.waiters {
                    let _ = w.send(());
                }
            }
            return;
        };
        k.stage = next;
        k.deadline = Instant::now() + wait;
        tracing::info!(pane = %self.meta.id, ?sig, "escalating kill");
        self.signal(sig);
    }

    fn signal(&mut self, sig: Signal) {
        // Once the main process has been reaped its PID may be reused;
        // never signal it after that.
        if self.child_exit.is_none() {
            self.pty.signal(sig);
        }
    }
}

fn deliver_exit(s: &mut Sub, exit_code: Option<u32>) {
    s.exit_pending = s.tx.try_send(SubEvent::Exited { exit_code }).is_err();
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::session::pty::{InputReceiver, input_channel};

    /// Records signals; the test drives output and exit by hand.
    struct FakePty {
        signals: Arc<Mutex<Vec<Signal>>>,
        sizes: Arc<Mutex<Vec<(u16, u16)>>>,
    }

    impl PtyBackend for FakePty {
        fn resize(&mut self, cols: u16, rows: u16) -> std::io::Result<()> {
            self.sizes.lock().unwrap().push((cols, rows));
            Ok(())
        }
        fn signal(&mut self, sig: Signal) {
            self.signals.lock().unwrap().push(sig);
        }
    }

    struct Fixture {
        handle: PaneHandle,
        pty: mpsc::Sender<PtyEvent>,
        input: InputReceiver,
        signals: Arc<Mutex<Vec<Signal>>>,
        sizes: Arc<Mutex<Vec<(u16, u16)>>>,
    }

    fn fixture(ring: usize) -> Fixture {
        let signals = Arc::new(Mutex::new(Vec::new()));
        let sizes = Arc::new(Mutex::new(Vec::new()));
        let (pty_tx, pty_rx) = mpsc::channel(16);
        let (input, input_rx) = input_channel(8);
        let handle = start(
            Meta {
                id: "1".into(),
                created_at: 1,
                pid: None,
                exited: None,
            },
            PaneCore::new(80, 24, ring, 10),
            Box::new(FakePty {
                signals: Arc::clone(&signals),
                sizes: Arc::clone(&sizes),
            }),
            pty_rx,
            input,
        );
        Fixture {
            handle,
            pty: pty_tx,
            input: input_rx,
            signals,
            sizes,
        }
    }

    async fn output(f: &Fixture, b: &'static [u8]) {
        f.pty
            .send(PtyEvent::Output(Bytes::from_static(b)))
            .await
            .unwrap();
    }

    /// Wait until the actor has taken every queued PTY event. The actor
    /// serves PTY events and commands in no fixed order, so tests settle
    /// before issuing a command that must observe earlier output.
    async fn settle(f: &Fixture) {
        while f.pty.capacity() < f.pty.max_capacity() {
            tokio::task::yield_now().await;
        }
    }

    async fn next(rx: &mut mpsc::Receiver<SubEvent>) -> SubEvent {
        tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("timed out")
            .expect("closed")
    }

    #[tokio::test]
    async fn attach_streams_output_and_exit() {
        let f = fixture(1024);
        output(&f, b"before").await;
        settle(&f).await;
        let mut a = f.handle.attach(Some(0), 100, 30).await.unwrap();
        assert_eq!(a.mode, ResumeMode::Incremental);
        assert_eq!(
            next(&mut a.events).await,
            SubEvent::Resume(Resume::Incremental {
                offset: 0,
                bytes: Bytes::from_static(b"before")
            })
        );
        assert_eq!(*f.sizes.lock().unwrap(), vec![(100, 30)]);
        output(&f, b"live").await;
        assert_eq!(
            next(&mut a.events).await,
            SubEvent::Output {
                offset: 6,
                bytes: Bytes::from_static(b"live")
            }
        );
        f.pty.send(PtyEvent::Eof).await.unwrap();
        f.pty.send(PtyEvent::ChildExited(Some(3))).await.unwrap();
        assert_eq!(
            next(&mut a.events).await,
            SubEvent::Exited { exit_code: Some(3) }
        );
        assert!(f.handle.is_exited());
        let info = f.handle.info().await.unwrap();
        assert_eq!(info.exited, Some(ExitInfo { exit_code: Some(3) }));
        assert_eq!((info.cols, info.rows), (100, 30));
    }

    #[tokio::test]
    async fn exit_waits_for_eof_or_grace() {
        let f = fixture(1024);
        let mut a = f.handle.attach(None, 80, 24).await.unwrap();
        assert!(matches!(next(&mut a.events).await, SubEvent::Resume(_)));
        // Child exits first; trailing output still arrives before Exited.
        f.pty.send(PtyEvent::ChildExited(Some(0))).await.unwrap();
        output(&f, b"tail").await;
        assert!(matches!(next(&mut a.events).await, SubEvent::Output { .. }));
        // No EOF (a background process holds the PTY): grace period ends it.
        assert_eq!(
            next(&mut a.events).await,
            SubEvent::Exited { exit_code: Some(0) }
        );
    }

    #[tokio::test]
    async fn slow_subscriber_is_resynced_without_blocking_others() {
        let f = fixture(1 << 20);
        let mut slow = f.handle.attach(None, 80, 24).await.unwrap();
        let mut fast = f.handle.attach(None, 80, 24).await.unwrap();
        assert!(matches!(next(&mut fast.events).await, SubEvent::Resume(_)));
        let total = SUB_QUEUE * 2;
        for _ in 0..total {
            output(&f, b"x").await;
            // The fast subscriber keeps up.
            assert!(matches!(
                next(&mut fast.events).await,
                SubEvent::Output { .. }
            ));
        }
        // The slow one received a prefix, then a resume that ends at the
        // current offset, with no gap.
        let mut have = 0u64;
        loop {
            match next(&mut slow.events).await {
                SubEvent::Resume(r) => {
                    if let Resume::Incremental { offset, .. } = &r {
                        assert!(*offset <= have, "gap: {offset} > {have}");
                    }
                    have = r.end_offset();
                }
                SubEvent::Output { offset, bytes } => {
                    assert_eq!(offset, have);
                    have += bytes.len() as u64;
                }
                SubEvent::Exited { .. } => unreachable!(),
            }
            if have == total as u64 {
                break;
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn kill_escalates_until_exit() {
        let f = fixture(1024);
        let h = f.handle.clone();
        let kill = tokio::spawn(async move { h.kill().await });
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(*f.signals.lock().unwrap(), vec![Signal::SIGHUP]);
        tokio::time::sleep(KILL_TERM_AFTER).await;
        assert_eq!(
            *f.signals.lock().unwrap(),
            vec![Signal::SIGHUP, Signal::SIGTERM]
        );
        tokio::time::sleep(KILL_KILL_AFTER).await;
        assert_eq!(
            *f.signals.lock().unwrap(),
            vec![Signal::SIGHUP, Signal::SIGTERM, Signal::SIGKILL]
        );
        assert!(!kill.is_finished());
        f.pty.send(PtyEvent::ChildExited(None)).await.unwrap();
        f.pty.send(PtyEvent::Eof).await.unwrap();
        kill.await.unwrap().unwrap();
        assert!(f.handle.is_exited());
    }

    #[tokio::test]
    async fn save_reports_changes_only() {
        let f = fixture(1024);
        output(&f, b"saved text").await;
        settle(&f).await;
        let saved = f.handle.save(false).await.unwrap().expect("dirty");
        assert!(String::from_utf8_lossy(&saved.screen).contains("saved text"));
        assert_eq!((saved.cols, saved.rows), (80, 24));
        assert_eq!(saved.exited, None);
        assert_eq!(f.handle.save(false).await.unwrap(), None);
        assert!(f.handle.save(true).await.unwrap().is_some());
        output(&f, b"!").await;
        settle(&f).await;
        assert!(f.handle.save(false).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn restored_exited_pane_reports_its_exit() {
        let (_tx, rx) = mpsc::channel(1);
        let (input, _input_rx) = input_channel(8);
        let h = start(
            Meta {
                id: "7".into(),
                created_at: 1,
                pid: None,
                exited: Some((ExitInfo { exit_code: Some(4) }, 1234)),
            },
            PaneCore::new(80, 24, 64, 10),
            Box::new(crate::session::pty::NoPty),
            rx,
            input,
        );
        assert!(h.is_exited());
        assert_eq!(h.exited_at(), Some(1234));
        let mut a = h.attach(None, 80, 24).await.unwrap();
        assert!(matches!(next(&mut a.events).await, SubEvent::Resume(_)));
        assert_eq!(
            next(&mut a.events).await,
            SubEvent::Exited { exit_code: Some(4) }
        );
        h.kill().await.unwrap();
        let saved = h.save(true).await.unwrap().unwrap();
        assert_eq!(saved.exited_at, Some(1234));
    }

    #[tokio::test]
    async fn input_is_rejected_when_full_or_exited() {
        let mut f = fixture(1024);
        f.handle.write_input(Bytes::from_static(b"12345")).unwrap();
        assert_eq!(
            f.handle.write_input(Bytes::from_static(b"6789")),
            Err(InputError::Full)
        );
        let b = f.input.recv().await.unwrap();
        f.input.consumed(b.len());
        f.handle.write_input(Bytes::from_static(b"6789")).unwrap();
        f.pty.send(PtyEvent::ChildExited(Some(0))).await.unwrap();
        f.pty.send(PtyEvent::Eof).await.unwrap();
        settle(&f).await;
        // Round trip: the exit has been processed.
        f.handle.info().await.unwrap();
        assert_eq!(
            f.handle.write_input(Bytes::from_static(b"x")),
            Err(InputError::Closed)
        );
    }
}
