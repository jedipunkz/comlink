//! Sessions, windows and panes (DESIGN.md §4.2), and saving and restoring
//! them (§5.6).
//!
//! The registry lock is held only for map updates, never across a spawn or
//! a call into a pane. The state directory lock is taken before the
//! registry lock, never while holding it.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use comlink_proto::{
    ExitInfo, Layout, PaneCommand, PaneId, PaneInfo, SessionId, SessionInfo, SplitDirection,
    WindowId, WindowInfo,
};
use tokio::sync::mpsc;

use super::actor::{self, Meta, PaneHandle};
use super::core::{CoreInit, PaneCore, cpu_bound};
use super::pty::{LocalPty, NoPty, SpawnSpec, input_channel, random_token};
use super::{INPUT_BUDGET, SessionConfig, SpawnRequest, now_secs, stream_base};
use crate::state::{SavedLayout, SavedPane, SavedSession, SavedWindow, StateDir};

/// Exited sessions are dropped from the list after this long.
const EXITED_RETENTION: Duration = Duration::from_secs(24 * 60 * 60);

/// Written below the saved screen of a restored pane (DESIGN.md §5.6.3):
/// leave the alternate screen, reset attributes, then a dim line. Mode 47,
/// not 1049: leaving 1049 also restores a saved cursor, (0, 0) if none, and
/// the mark would overwrite the second line.
const RESTORED_MARK: &[u8] = b"\x1b[?47l\x1b[0m\r\n\x1b[2m-- restored --\x1b[0m\r\n";

#[derive(Debug, thiserror::Error)]
pub enum ManagerError {
    #[error("pane limit reached ({0})")]
    TooManyPanes(usize),
    #[error("spawn failed: {0:#}")]
    Spawn(anyhow::Error),
    #[error("no session {0}")]
    SessionNotFound(String),
    #[error("no pane {0}")]
    PaneNotFound(String),
}

struct Window {
    id: WindowId,
    name: Option<String>,
    layout: Layout,
    active_pane: PaneId,
}

struct Session {
    id: SessionId,
    name: Option<String>,
    created_at: u64,
    windows: Vec<Window>,
    active_window: WindowId,
}

impl Session {
    fn window_mut(&mut self, id: &str) -> Option<&mut Window> {
        self.windows.iter_mut().find(|w| w.id == id)
    }
}

struct PaneEntry {
    session: SessionId,
    window: WindowId,
    handle: PaneHandle,
}

#[derive(Default)]
struct Inner {
    sessions: HashMap<SessionId, Session>,
    panes: HashMap<PaneId, PaneEntry>,
    /// Spawns in progress, counted against the limit.
    reserved: usize,
    next_session: u64,
    next_window: u64,
    next_pane: u64,
}

impl Inner {
    fn take_id(counter: &mut u64) -> String {
        *counter += 1;
        (*counter - 1).to_string()
    }

    /// Remove a pane from its window, the window from its session once
    /// empty, and the session once it has no windows.
    fn remove_pane(&mut self, pane: &str) {
        let Some(entry) = self.panes.remove(pane) else {
            return;
        };
        let Some(session) = self.sessions.get_mut(&entry.session) else {
            return;
        };
        if let Some(window) = session.window_mut(&entry.window) {
            if window.layout.remove(pane) {
                if window.active_pane == pane {
                    window.active_pane = window.layout.panes()[0].clone();
                }
            } else {
                session.windows.retain(|w| w.id != entry.window);
            }
        }
        match session.windows.first() {
            None => {
                self.sessions.remove(&entry.session);
            }
            Some(first)
                if !session
                    .windows
                    .iter()
                    .any(|w| w.id == session.active_window) =>
            {
                session.active_window = first.id.clone();
            }
            Some(_) => {}
        }
    }

    fn saved_layout(&self) -> SavedLayout {
        let mut sessions: Vec<&Session> = self.sessions.values().collect();
        sessions.sort_by_key(|s| s.id.parse::<u64>().unwrap_or(u64::MAX));
        SavedLayout {
            next_session: self.next_session,
            next_window: self.next_window,
            next_pane: self.next_pane,
            sessions: sessions
                .into_iter()
                .map(|s| SavedSession {
                    id: s.id.clone(),
                    name: s.name.clone(),
                    created_at: s.created_at,
                    active_window: s.active_window.clone(),
                    windows: s
                        .windows
                        .iter()
                        .map(|w| SavedWindow {
                            id: w.id.clone(),
                            name: w.name.clone(),
                            layout: w.layout.clone(),
                            active_pane: w.active_pane.clone(),
                        })
                        .collect(),
                })
                .collect(),
        }
    }
}

/// What to start in a new pane.
struct PaneStart {
    cols: u16,
    rows: u16,
    command: Option<Vec<String>>,
    env: Vec<(String, String)>,
    cwd: Option<PathBuf>,
    /// Saved screen to show first (restore).
    screen: Option<Vec<u8>>,
}

impl From<SpawnRequest> for PaneStart {
    fn from(r: SpawnRequest) -> Self {
        PaneStart {
            cols: r.cols,
            rows: r.rows,
            command: r.command,
            env: r.env,
            cwd: None,
            screen: None,
        }
    }
}

pub struct SessionManager {
    cfg: SessionConfig,
    inner: Mutex<Inner>,
    /// Where state is saved; `None` when saving is off.
    state: Mutex<Option<StateDir>>,
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

impl SessionManager {
    pub fn new(cfg: SessionConfig) -> Self {
        Self {
            cfg,
            inner: Mutex::new(Inner {
                next_session: 1,
                next_window: 1,
                next_pane: 1,
                ..Inner::default()
            }),
            state: Mutex::new(None),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        // A panic while holding the lock leaves the maps usable.
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn state(&self) -> MutexGuard<'_, Option<StateDir>> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Count a pane that is about to be spawned against the limit and take
    /// its ID.
    fn reserve(&self, inner: &mut Inner) -> Result<PaneId, ManagerError> {
        if inner.panes.len() + inner.reserved >= self.cfg.max_panes {
            return Err(ManagerError::TooManyPanes(self.cfg.max_panes));
        }
        inner.reserved += 1;
        Ok(Inner::take_id(&mut inner.next_pane))
    }

    async fn start_pane(
        &self,
        session_id: &str,
        pane_id: &str,
        start: PaneStart,
    ) -> anyhow::Result<PaneHandle> {
        let token = random_token()?;
        let spec = SpawnSpec {
            session_id: session_id.to_string(),
            pane_id: pane_id.to_string(),
            cols: start.cols,
            rows: start.rows,
            command: start.command,
            env: start.env,
            cwd: start.cwd,
            token: token.clone(),
        };
        let shell = self.cfg.shell.clone();
        let spawned =
            tokio::task::spawn_blocking(move || LocalPty::spawn(&spec, &shell, INPUT_BUDGET))
                .await
                .unwrap_or_else(|e| Err(anyhow::anyhow!("spawn task failed: {e}")))?;
        let core = self.core(start.cols, start.rows, Some(token), start.screen);
        let meta = Meta {
            id: pane_id.to_string(),
            created_at: now_secs(),
            pid: spawned.pty.pid(),
            exited: None,
        };
        Ok(actor::start(
            meta,
            core,
            Box::new(spawned.pty),
            spawned.events,
            spawned.input,
        ))
    }

    fn core(
        &self,
        cols: u16,
        rows: u16,
        token: Option<String>,
        screen: Option<Vec<u8>>,
    ) -> PaneCore {
        PaneCore::with_init(
            cols,
            rows,
            self.cfg.scrollback_bytes,
            self.cfg.snapshot_scrollback_lines,
            CoreInit {
                base: stream_base(),
                token,
                screen,
            },
        )
    }

    /// A pane with no process that shows `screen` and reports `exit`.
    fn exited_pane(
        &self,
        id: &str,
        cols: u16,
        rows: u16,
        screen: Vec<u8>,
        exit: (ExitInfo, u64),
    ) -> PaneHandle {
        let (_, events) = mpsc::channel(1);
        let (input, _) = input_channel(1);
        actor::start(
            Meta {
                id: id.to_string(),
                created_at: now_secs(),
                pid: None,
                exited: Some(exit),
            },
            self.core(cols, rows, None, Some(screen)),
            Box::new(NoPty),
            events,
            input,
        )
    }

    /// Insert a spawned pane with `place`, or kill it if its place is gone.
    fn insert(
        &self,
        spawned: anyhow::Result<PaneHandle>,
        place: impl FnOnce(&mut Inner, &PaneId) -> Result<(SessionId, WindowId), ManagerError>,
    ) -> Result<(SessionId, PaneId), ManagerError> {
        let mut inner = self.lock();
        inner.reserved -= 1;
        let handle = spawned.map_err(ManagerError::Spawn)?;
        let pane = handle.id().clone();
        match place(&mut inner, &pane) {
            Ok((session, window)) => {
                inner.panes.insert(
                    pane.clone(),
                    PaneEntry {
                        session: session.clone(),
                        window,
                        handle,
                    },
                );
                tracing::info!(session = %session, pane = %pane, "pane created");
                Ok((session, pane))
            }
            Err(e) => {
                drop(inner);
                tokio::spawn(async move { handle.kill().await });
                Err(e)
            }
        }
    }

    pub async fn create_session(&self, req: SpawnRequest) -> Result<SessionInfo, ManagerError> {
        let (session_id, window_id, pane_id) = {
            let mut inner = self.lock();
            let pane = self.reserve(&mut inner)?;
            let session = Inner::take_id(&mut inner.next_session);
            let window = Inner::take_id(&mut inner.next_window);
            (session, window, pane)
        };
        let name = req.name.clone();
        let spawned = self.start_pane(&session_id, &pane_id, req.into()).await;
        self.insert(spawned, |inner, pane| {
            inner.sessions.insert(
                session_id.clone(),
                Session {
                    id: session_id.clone(),
                    name,
                    created_at: now_secs(),
                    windows: vec![Window {
                        id: window_id.clone(),
                        name: None,
                        layout: Layout::Pane(pane.clone()),
                        active_pane: pane.clone(),
                    }],
                    active_window: window_id.clone(),
                },
            );
            Ok((session_id.clone(), window_id))
        })?;
        self.save_layout();
        self.session_info(&session_id)
            .await
            .ok_or(ManagerError::SessionNotFound(session_id))
    }

    /// Add a window to a session; it starts in the working directory of the
    /// session's active pane and becomes the active window.
    pub async fn create_window(
        &self,
        session_id: &str,
        req: SpawnRequest,
    ) -> Result<(SessionInfo, PaneId), ManagerError> {
        let not_found = || ManagerError::SessionNotFound(session_id.to_string());
        let (pane_id, window_id, near) = {
            let mut inner = self.lock();
            let session = inner.sessions.get(session_id).ok_or_else(not_found)?;
            let active = session
                .windows
                .iter()
                .find(|w| w.id == session.active_window)
                .map(|w| w.active_pane.clone());
            let near = active
                .and_then(|p| inner.panes.get(&p))
                .map(|e| e.handle.clone());
            let pane = self.reserve(&mut inner)?;
            let window = Inner::take_id(&mut inner.next_window);
            (pane, window, near)
        };
        let name = req.name.clone();
        let mut start = PaneStart::from(req);
        start.cwd = near.and_then(|h| h.cwd());
        let spawned = self.start_pane(session_id, &pane_id, start).await;
        self.insert(spawned, |inner, pane| {
            let session = inner.sessions.get_mut(session_id).ok_or_else(not_found)?;
            session.windows.push(Window {
                id: window_id.clone(),
                name,
                layout: Layout::Pane(pane.clone()),
                active_pane: pane.clone(),
            });
            session.active_window = window_id.clone();
            Ok((session_id.to_string(), window_id))
        })?;
        self.save_layout();
        let info = self.session_info(session_id).await.ok_or_else(not_found)?;
        Ok((info, pane_id))
    }

    /// Split a pane. The new pane starts in the working directory of the
    /// pane it splits and becomes the active one.
    pub async fn split_pane(
        &self,
        target: &str,
        direction: SplitDirection,
        req: SpawnRequest,
    ) -> Result<(SessionInfo, PaneId), ManagerError> {
        let not_found = || ManagerError::PaneNotFound(target.to_string());
        let (session_id, window_id, pane_id, near) = {
            let mut inner = self.lock();
            let entry = inner.panes.get(target).ok_or_else(not_found)?;
            let (session, window, near) = (
                entry.session.clone(),
                entry.window.clone(),
                entry.handle.clone(),
            );
            let pane = self.reserve(&mut inner)?;
            (session, window, pane, near)
        };
        let mut start = PaneStart::from(req);
        start.cwd = near.cwd();
        let spawned = self.start_pane(&session_id, &pane_id, start).await;
        self.insert(spawned, |inner, pane| {
            if !inner.panes.contains_key(target) {
                return Err(not_found());
            }
            let session = inner.sessions.get_mut(&session_id).ok_or_else(not_found)?;
            let window = session.window_mut(&window_id).ok_or_else(not_found)?;
            if !window.layout.split(target, direction, pane.clone()) {
                return Err(not_found());
            }
            window.active_pane = pane.clone();
            session.active_window = window_id.clone();
            Ok((session_id.clone(), window_id.clone()))
        })?;
        self.save_layout();
        let info = self
            .session_info(&session_id)
            .await
            .ok_or(ManagerError::SessionNotFound(session_id))?;
        Ok((info, pane_id))
    }

    /// Make a pane and its window the active ones of their session.
    pub fn select_pane(&self, pane: &str) -> Result<(), ManagerError> {
        {
            let mut inner = self.lock();
            let entry = inner
                .panes
                .get(pane)
                .ok_or_else(|| ManagerError::PaneNotFound(pane.to_string()))?;
            let (session, window) = (entry.session.clone(), entry.window.clone());
            if let Some(s) = inner.sessions.get_mut(&session) {
                s.active_window = window.clone();
                if let Some(w) = s.window_mut(&window) {
                    w.active_pane = pane.to_string();
                }
            }
        }
        self.save_layout();
        Ok(())
    }

    /// Set (or with `None` remove) a session's name.
    pub fn rename_session(&self, session: &str, name: Option<String>) -> Result<(), ManagerError> {
        {
            let mut inner = self.lock();
            let s = inner
                .sessions
                .get_mut(session)
                .ok_or_else(|| ManagerError::SessionNotFound(session.to_string()))?;
            s.name = name;
        }
        self.save_layout();
        Ok(())
    }

    /// The pane to attach to: `pane`, or the session's active pane.
    pub fn pane(&self, session: &str, pane: Option<&str>) -> Result<PaneHandle, ManagerError> {
        let inner = self.lock();
        let s = inner
            .sessions
            .get(session)
            .ok_or_else(|| ManagerError::SessionNotFound(session.to_string()))?;
        let id = match pane {
            Some(p) => p.to_string(),
            None => s
                .windows
                .iter()
                .find(|w| w.id == s.active_window)
                .map(|w| w.active_pane.clone())
                .unwrap_or_default(),
        };
        inner
            .panes
            .get(&id)
            .filter(|e| e.session == session)
            .map(|e| e.handle.clone())
            .ok_or(ManagerError::PaneNotFound(id))
    }

    /// Terminate a pane's processes, then remove it.
    pub async fn kill_pane(&self, pane: &str) -> Result<(), ManagerError> {
        let handle = self
            .lock()
            .panes
            .get(pane)
            .map(|e| e.handle.clone())
            .ok_or_else(|| ManagerError::PaneNotFound(pane.to_string()))?;
        let _ = handle.kill().await;
        if !handle.is_exited() {
            tracing::warn!(pane, "processes survived SIGKILL; removing anyway");
        }
        self.remove_panes(&[pane.to_string()]);
        Ok(())
    }

    /// Terminate every pane of a session, then remove it.
    pub async fn kill_session(&self, session: &str) -> Result<(), ManagerError> {
        let handles: Vec<PaneHandle> = {
            let inner = self.lock();
            if !inner.sessions.contains_key(session) {
                return Err(ManagerError::SessionNotFound(session.to_string()));
            }
            inner
                .panes
                .values()
                .filter(|e| e.session == session)
                .map(|e| e.handle.clone())
                .collect()
        };
        let mut kills = tokio::task::JoinSet::new();
        for h in handles.clone() {
            kills.spawn(async move { h.kill().await });
        }
        while kills.join_next().await.is_some() {}
        let ids: Vec<PaneId> = handles.iter().map(|h| h.id().clone()).collect();
        self.remove_panes(&ids);
        // A session without panes (none could be restored) goes too.
        self.lock().sessions.remove(session);
        self.save_layout();
        Ok(())
    }

    fn remove_panes(&self, ids: &[PaneId]) {
        {
            let mut inner = self.lock();
            for id in ids {
                inner.remove_pane(id);
            }
        }
        if let Some(dir) = self.state().as_ref() {
            for id in ids {
                dir.remove_pane(id);
            }
        }
        self.save_layout();
    }

    /// Panes of `session` in window and layout order, with their window.
    fn panes_of(inner: &Inner, session: &Session) -> Vec<(WindowId, PaneHandle)> {
        session
            .windows
            .iter()
            .flat_map(|w| {
                w.layout
                    .panes()
                    .into_iter()
                    .filter_map(|p| inner.panes.get(p))
                    .map(|e| (w.id.clone(), e.handle.clone()))
            })
            .collect()
    }

    pub async fn session_info(&self, id: &str) -> Option<SessionInfo> {
        let (skeleton, panes) = {
            let inner = self.lock();
            let s = inner.sessions.get(id)?;
            (Skeleton::of(s), Self::panes_of(&inner, s))
        };
        Some(skeleton.info(panes).await)
    }

    /// The foreground program of each pane of a session, in window order.
    pub async fn pane_commands(&self, id: &str) -> Result<Vec<PaneCommand>, ManagerError> {
        let panes = {
            let inner = self.lock();
            let s = inner
                .sessions
                .get(id)
                .ok_or_else(|| ManagerError::SessionNotFound(id.to_string()))?;
            Self::panes_of(&inner, s)
        };
        let mut out = Vec::with_capacity(panes.len());
        for (_, h) in panes {
            let Ok(command) = h.command().await else {
                continue;
            };
            out.push(PaneCommand {
                pane_id: h.id().clone(),
                command,
            });
        }
        Ok(out)
    }

    pub async fn list(&self) -> Vec<SessionInfo> {
        let now = now_secs();
        let sessions: Vec<(Skeleton, Vec<(WindowId, PaneHandle)>)> = {
            let inner = self.lock();
            inner
                .sessions
                .values()
                .map(|s| (Skeleton::of(s), Self::panes_of(&inner, s)))
                .collect()
        };
        let mut list = Vec::with_capacity(sessions.len());
        let mut expired = Vec::new();
        for (skeleton, panes) in sessions {
            let exited_at = panes
                .iter()
                .map(|(_, h)| h.exited_at())
                .collect::<Option<Vec<u64>>>()
                .and_then(|t| t.into_iter().max());
            if exited_at.is_some_and(|t| now.saturating_sub(t) >= EXITED_RETENTION.as_secs()) {
                expired.extend(panes.iter().map(|(_, h)| h.id().clone()));
                continue;
            }
            list.push(skeleton.info(panes).await);
        }
        if !expired.is_empty() {
            self.remove_panes(&expired);
        }
        list.sort_by_key(|i| (i.created_at, i.id.parse::<u64>().unwrap_or(u64::MAX)));
        list
    }

    // ------------------------------------------------------------ state

    /// Write the layout file now (DESIGN.md §5.6.2).
    fn save_layout(&self) {
        let state = self.state();
        let Some(dir) = state.as_ref() else { return };
        let layout = self.lock().saved_layout();
        if let Err(e) = dir.save_layout(&layout) {
            tracing::warn!(error = format!("{e:#}"), "cannot save the session layout");
        }
    }

    /// Save every pane that changed since its last save (all with `force`),
    /// and with `force` the layout too. Does nothing while saving is off.
    pub async fn save(&self, force: bool) {
        if self.state().is_none() {
            return;
        }
        let handles: Vec<PaneHandle> = self
            .lock()
            .panes
            .values()
            .map(|e| e.handle.clone())
            .collect();
        for h in handles {
            let Ok(Some(saved)) = h.save(force).await else {
                continue;
            };
            let state = self.state();
            // Removed meanwhile: do not bring its file back.
            if !self.lock().panes.contains_key(h.id()) {
                continue;
            }
            if let Some(dir) = state.as_ref()
                && let Err(e) = cpu_bound(|| dir.save_pane(h.id(), &saved))
            {
                tracing::warn!(pane = %h.id(), error = format!("{e:#}"), "cannot save pane");
            }
        }
        if force {
            self.save_layout();
        }
    }

    /// Use `dir` for saving from now on (e.g. after the runtime directory
    /// was re-created).
    pub fn set_state_dir(&self, dir: StateDir) {
        *self.state() = Some(dir);
        self.save_layout();
    }

    /// Recreate the sessions saved in `dir` (DESIGN.md §5.6.3), then save
    /// to it from now on. Call before serving clients.
    pub async fn restore(&self, dir: StateDir) {
        let layout = match dir.load_layout() {
            Ok(Some(l)) => l,
            Ok(None) => {
                self.set_state_dir(dir);
                return;
            }
            Err(e) => {
                tracing::error!(
                    error = format!("{e:#}"),
                    "saved sessions cannot be read; moved aside, starting empty"
                );
                dir.set_aside_layout();
                self.set_state_dir(dir);
                return;
            }
        };
        let mut restored = 0;
        for s in &layout.sessions {
            let mut windows = Vec::new();
            for w in &s.windows {
                let mut started = Vec::new();
                for pane in w.layout.panes() {
                    let saved = dir.load_pane(pane).unwrap_or_else(|e| {
                        tracing::warn!(pane = %pane, error = format!("{e:#}"), "saved pane unreadable");
                        None
                    });
                    let handle = self.restore_pane(&s.id, pane, saved).await;
                    started.push((pane.clone(), handle));
                }
                let mut inner = self.lock();
                for (pane, handle) in started {
                    inner.panes.insert(
                        pane,
                        PaneEntry {
                            session: s.id.clone(),
                            window: w.id.clone(),
                            handle,
                        },
                    );
                    restored += 1;
                }
                let active_pane = if w.layout.panes().contains(&&w.active_pane) {
                    w.active_pane.clone()
                } else {
                    w.layout.panes()[0].clone()
                };
                windows.push(Window {
                    id: w.id.clone(),
                    name: w.name.clone(),
                    layout: w.layout.clone(),
                    active_pane,
                });
            }
            let Some(first) = windows.first() else {
                continue;
            };
            let active_window = if windows.iter().any(|w| w.id == s.active_window) {
                s.active_window.clone()
            } else {
                first.id.clone()
            };
            self.lock().sessions.insert(
                s.id.clone(),
                Session {
                    id: s.id.clone(),
                    name: s.name.clone(),
                    created_at: s.created_at,
                    windows,
                    active_window,
                },
            );
        }
        {
            // Never reuse an ID, even if the counters were not saved right.
            let mut inner = self.lock();
            let max = |ids: &mut dyn Iterator<Item = &String>| {
                ids.filter_map(|i| i.parse::<u64>().ok())
                    .max()
                    .map_or(0, |m| m + 1)
            };
            let next_session = max(&mut inner.sessions.keys());
            let next_window = max(&mut inner.panes.values().map(|e| &e.window));
            let next_pane = max(&mut inner.panes.keys());
            inner.next_session = layout.next_session.max(next_session).max(1);
            inner.next_window = layout.next_window.max(next_window).max(1);
            inner.next_pane = layout.next_pane.max(next_pane).max(1);
        }
        tracing::info!(
            sessions = layout.sessions.len(),
            panes = restored,
            "sessions restored"
        );
        self.set_state_dir(dir);
    }

    async fn restore_pane(
        &self,
        session: &str,
        pane: &str,
        saved: Option<SavedPane>,
    ) -> PaneHandle {
        let Some(saved) = saved else {
            return self
                .restore_spawn(
                    session,
                    pane,
                    PaneStart {
                        cols: 80,
                        rows: 24,
                        command: None,
                        env: Vec::new(),
                        cwd: None,
                        screen: None,
                    },
                )
                .await;
        };
        let (cols, rows) = (saved.cols.max(1), saved.rows.max(1));
        if let Some(exit) = saved.exited {
            let at = saved.exited_at.unwrap_or_else(now_secs);
            return self.exited_pane(pane, cols, rows, saved.screen, (exit, at));
        }
        let shell = self.cfg.shell.to_string_lossy().into_owned();
        let command = saved.resume.map(|cmd| {
            vec![
                shell.clone(),
                "-c".into(),
                format!("{cmd}\nexec {}", sh_quote(&shell)),
            ]
        });
        let mut screen = saved.screen;
        screen.extend_from_slice(RESTORED_MARK);
        self.restore_spawn(
            session,
            pane,
            PaneStart {
                cols,
                rows,
                command,
                env: Vec::new(),
                cwd: saved.cwd.map(|c| PathBuf::from(OsStr::from_bytes(&c))),
                screen: Some(screen),
            },
        )
        .await
    }

    async fn restore_spawn(&self, session: &str, pane: &str, start: PaneStart) -> PaneHandle {
        let (cols, rows) = (start.cols, start.rows);
        let mut screen = start.screen.clone().unwrap_or_default();
        match self.start_pane(session, pane, start).await {
            Ok(h) => h,
            Err(e) => {
                tracing::warn!(pane, error = format!("{e:#}"), "cannot restart pane");
                screen.extend_from_slice(format!("[comlink] cannot restart: {e:#}\r\n").as_bytes());
                self.exited_pane(
                    pane,
                    cols,
                    rows,
                    screen,
                    (ExitInfo { exit_code: None }, now_secs()),
                )
            }
        }
    }
}

/// A session's fields without its panes' state, taken under the lock.
struct Skeleton {
    id: SessionId,
    name: Option<String>,
    created_at: u64,
    windows: Vec<WindowInfo>,
    active_window: WindowId,
}

impl Skeleton {
    fn of(s: &Session) -> Self {
        Skeleton {
            id: s.id.clone(),
            name: s.name.clone(),
            created_at: s.created_at,
            windows: s
                .windows
                .iter()
                .map(|w| WindowInfo {
                    id: w.id.clone(),
                    name: w.name.clone(),
                    layout: w.layout.clone(),
                    active_pane: w.active_pane.clone(),
                })
                .collect(),
            active_window: s.active_window.clone(),
        }
    }

    async fn info(self, panes: Vec<(WindowId, PaneHandle)>) -> SessionInfo {
        let active = self
            .windows
            .iter()
            .find(|w| w.id == self.active_window)
            .map(|w| w.active_pane.clone());
        let mut infos = Vec::with_capacity(panes.len());
        let mut last_exit: Option<(u64, ExitInfo)> = None;
        let mut all_exited = !panes.is_empty();
        for (window, h) in panes {
            let Ok(st) = h.info().await else { continue };
            match (&st.exited, h.exited_at()) {
                (Some(e), Some(t)) if last_exit.as_ref().is_none_or(|(lt, _)| t >= *lt) => {
                    last_exit = Some((t, e.clone()));
                }
                (Some(_), _) => {}
                (None, _) => all_exited = false,
            }
            infos.push(PaneInfo {
                id: h.id().clone(),
                window_id: window,
                cols: st.cols,
                rows: st.rows,
                attached_clients: st.attached_clients,
                last_active: st.last_active,
                exited: st.exited,
            });
        }
        let (cols, rows) = active
            .and_then(|a| infos.iter().find(|p| p.id == a))
            .map_or((0, 0), |p| (p.cols, p.rows));
        SessionInfo {
            id: self.id,
            name: self.name,
            created_at: self.created_at,
            last_active: infos
                .iter()
                .map(|p| p.last_active)
                .max()
                .unwrap_or(self.created_at),
            cols,
            rows,
            attached_clients: infos.iter().map(|p| p.attached_clients).sum(),
            exited: all_exited.then(|| last_exit.map(|(_, e)| e)).flatten(),
            windows: self.windows,
            panes: infos,
            active_window: self.active_window,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::core::CoreInit;

    fn restored(output: &[u8]) -> String {
        let mut old = PaneCore::new(40, 5, 1024, 10);
        old.push(output);
        let mut screen = old.snapshot().data;
        screen.extend_from_slice(RESTORED_MARK);
        let init = CoreInit {
            screen: Some(screen),
            ..Default::default()
        };
        let mut c = PaneCore::with_init(40, 5, 1024, 10, init);
        String::from_utf8_lossy(&c.snapshot().data).into_owned()
    }

    #[test]
    fn restored_mark_goes_below_the_saved_screen() {
        let text = restored(b"$ cmd\r\nout\r\n$ ");
        let (screen, mark) = (text.find("out").unwrap(), text.find("restored").unwrap());
        assert!(screen < mark, "{text:?}");
        // A full-screen program's screen is left; the new shell starts on
        // the main screen.
        let text = restored(b"main\r\n\x1b[?1049hfull screen");
        assert!(
            !text.contains("full screen") && text.contains("restored"),
            "{text:?}"
        );
    }
}
