//! Session registry: ids to handles. The lock is held only for map updates,
//! never across a spawn or a call into a session.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use comlink_proto::{SessionId, SessionInfo};

use super::actor::{self, Meta, SessionHandle};
use super::core::SessionCore;
use super::pty::LocalPty;
use super::{INPUT_BUDGET, SessionConfig, SpawnRequest, now_secs};

/// Exited sessions are dropped from the list after this long.
const EXITED_RETENTION: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Debug, thiserror::Error)]
pub enum ManagerError {
    #[error("session limit reached ({0})")]
    TooManySessions(usize),
    #[error("spawn failed: {0:#}")]
    Spawn(anyhow::Error),
}

#[derive(Default)]
struct Inner {
    sessions: HashMap<SessionId, SessionHandle>,
    /// Spawns in progress, counted against the limit.
    reserved: usize,
}

pub struct SessionManager {
    cfg: SessionConfig,
    inner: Mutex<Inner>,
    next_id: AtomicU64,
}

impl SessionManager {
    pub fn new(cfg: SessionConfig) -> Self {
        Self {
            cfg,
            inner: Mutex::new(Inner::default()),
            next_id: AtomicU64::new(1),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        // A panic while holding the lock leaves the map usable.
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub async fn create(&self, req: SpawnRequest) -> Result<SessionHandle, ManagerError> {
        {
            let mut inner = self.lock();
            if inner.sessions.len() + inner.reserved >= self.cfg.max_sessions {
                return Err(ManagerError::TooManySessions(self.cfg.max_sessions));
            }
            inner.reserved += 1;
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed).to_string();
        let spawned = {
            let (id, cfg, req) = (id.clone(), self.cfg.clone(), req.clone());
            tokio::task::spawn_blocking(move || {
                LocalPty::spawn(&id, &req, &cfg.shell, INPUT_BUDGET)
            })
            .await
            .unwrap_or_else(|e| Err(anyhow::anyhow!("spawn task failed: {e}")))
        };
        let result = spawned.map(|s| {
            let core = SessionCore::new(
                req.cols,
                req.rows,
                self.cfg.scrollback_bytes,
                self.cfg.snapshot_scrollback_lines,
            );
            let meta = Meta {
                id: id.clone(),
                name: req.name,
                created_at: now_secs(),
            };
            actor::start(meta, core, Box::new(s.pty), s.events, s.input)
        });
        let mut inner = self.lock();
        inner.reserved -= 1;
        let handle = result.map_err(ManagerError::Spawn)?;
        inner.sessions.insert(id, handle.clone());
        tracing::info!(session = %handle.id(), "session created");
        Ok(handle)
    }

    pub fn get(&self, id: &str) -> Option<SessionHandle> {
        self.lock().sessions.get(id).cloned()
    }

    pub fn remove(&self, id: &str) -> Option<SessionHandle> {
        self.lock().sessions.remove(id)
    }

    pub async fn list(&self) -> Vec<SessionInfo> {
        let now = now_secs();
        let handles: Vec<SessionHandle> = {
            let mut inner = self.lock();
            inner.sessions.retain(|_, h| {
                h.exited_at()
                    .is_none_or(|t| now.saturating_sub(t) < EXITED_RETENTION.as_secs())
            });
            inner.sessions.values().cloned().collect()
        };
        let mut list = Vec::with_capacity(handles.len());
        for h in handles {
            if let Ok(info) = h.info().await {
                list.push(info);
            }
        }
        list.sort_by_key(|i| (i.created_at, i.id.parse::<u64>().unwrap_or(u64::MAX)));
        list
    }
}
