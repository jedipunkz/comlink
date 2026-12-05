//! Output history of one pane, independent of how the bytes are produced
//! (DESIGN.md §5.1–§5.3).
//!
//! `PaneCore` owns the ring buffer and the server-side terminal model and
//! decides how a client at a given offset is brought up to date. It does no
//! I/O and holds no locks; the session actor owns it exclusively.

use bytes::Bytes;
use comlink_proto::{ResumeMode, Snapshot, clamp_size};

use crate::ring::RingBuffer;
use crate::term::{ResumeRequest, TermModel};

/// Initial data for a client that attaches or resyncs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resume {
    /// Replay `bytes`, which start at stream offset `offset`.
    Incremental { offset: u64, bytes: Bytes },
    /// The client resets its terminal and applies the snapshot.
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

    pub fn mode(&self) -> ResumeMode {
        match self {
            Resume::Incremental { .. } => ResumeMode::Incremental,
            Resume::Snapshot(_) => ResumeMode::Snapshot,
        }
    }
}

/// Run CPU-bound `f` (a snapshot takes tens of milliseconds with a full
/// scrollback) without holding up the other tasks queued on this tokio
/// worker thread (#10). On a current-thread runtime, which cannot hand its
/// tasks to another thread, `f` simply runs.
pub(crate) fn cpu_bound<R>(f: impl FnOnce() -> R) -> R {
    use tokio::runtime::{Handle, RuntimeFlavor};
    match Handle::try_current() {
        Ok(h) if h.runtime_flavor() == RuntimeFlavor::MultiThread => tokio::task::block_in_place(f),
        _ => f(),
    }
}

pub struct PaneCore {
    ring: RingBuffer,
    term: TermModel,
}

/// How a [`PaneCore`] starts.
#[derive(Debug, Clone, Default)]
pub struct CoreInit {
    /// Offset of the first byte (DESIGN.md §5.1).
    pub base: u64,
    /// Token that resume registrations must carry (DESIGN.md §5.7).
    pub token: Option<String>,
    /// Saved snapshot data to show before any output (DESIGN.md §5.6.3).
    pub screen: Option<Vec<u8>>,
}

impl PaneCore {
    pub fn new(cols: u16, rows: u16, scrollback_bytes: usize, snapshot_lines: usize) -> Self {
        Self::with_init(
            cols,
            rows,
            scrollback_bytes,
            snapshot_lines,
            CoreInit::default(),
        )
    }

    pub fn with_init(
        cols: u16,
        rows: u16,
        scrollback_bytes: usize,
        snapshot_lines: usize,
        init: CoreInit,
    ) -> Self {
        let (cols, rows) = clamp_size(cols, rows);
        let mut term = TermModel::new(cols, rows, snapshot_lines, init.token);
        if let Some(screen) = init.screen {
            term.process(&screen);
            // Queries in a replayed screen were answered by the old PTY.
            term.take_replies();
        }
        Self {
            ring: RingBuffer::starting_at(scrollback_bytes, init.base),
            term,
        }
    }

    /// The current screen and scrollback, for saving.
    pub fn snapshot(&mut self) -> Snapshot {
        let end = self.ring.end();
        cpu_bound(|| self.term.snapshot(end))
    }

    /// The last resume registration seen in the output since the previous
    /// call.
    pub fn take_resume(&mut self) -> Option<ResumeRequest> {
        self.term.take_resume()
    }

    /// Answers to terminal queries in the output since the previous call.
    pub fn take_replies(&mut self) -> Vec<u8> {
        self.term.take_replies()
    }

    /// Offset one past the newest byte.
    pub fn end(&self) -> u64 {
        self.ring.end()
    }

    /// Record output. Returns the stream offset of `bytes[0]`.
    pub fn push(&mut self, bytes: &[u8]) -> u64 {
        let offset = self.ring.end();
        self.ring.push(bytes);
        self.term.process(bytes);
        offset
    }

    pub fn size(&self) -> (u16, u16) {
        self.term.size()
    }

    /// Returns `true` if the size changed.
    pub fn resize(&mut self, cols: u16, rows: u16) -> bool {
        let (cols, rows) = clamp_size(cols, rows);
        if self.term.size() == (cols, rows) {
            return false;
        }
        self.term.resize(cols, rows);
        true
    }

    /// Data a client at `last_offset` needs to reach `end()`.
    ///
    /// Incremental replay is used if `last_offset` is retained and at most
    /// `max_replay` bytes behind; otherwise a snapshot is produced.
    pub fn resume(&mut self, last_offset: Option<u64>, max_replay: usize) -> Resume {
        let end = self.ring.end();
        let replay = last_offset
            .filter(|&o| o <= end && end - o <= max_replay as u64)
            .and_then(|o| self.ring.read_from(o).map(|b| (o, b)));
        match replay {
            Some((offset, bytes)) => Resume::Incremental {
                offset,
                bytes: Bytes::from(bytes),
            },
            None => Resume::Snapshot(cpu_bound(|| self.term.snapshot(end))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use comlink_proto::{MAX_COLS, MAX_ROWS};

    #[test]
    fn client_sizes_are_clamped() {
        let mut core = PaneCore::new(u16::MAX, u16::MAX, 1024, 10);
        assert_eq!(core.size(), (MAX_COLS, MAX_ROWS));
        assert!(core.resize(80, 0));
        assert_eq!(core.size(), (80, 1));
        assert!(core.resize(u16::MAX, 30));
        assert_eq!(core.size(), (MAX_COLS, 30));
        assert!(!core.resize(u16::MAX, 30));
    }

    fn snapshot_resume() -> Resume {
        let mut core = PaneCore::new(80, 24, 1024, 100);
        core.push(b"hello");
        core.resume(None, usize::MAX)
    }

    #[test]
    fn snapshot_outside_a_runtime() {
        assert_eq!(snapshot_resume().mode(), ResumeMode::Snapshot);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn snapshot_on_a_current_thread_runtime() {
        assert_eq!(snapshot_resume().mode(), ResumeMode::Snapshot);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn snapshot_on_a_multi_thread_runtime_lets_other_tasks_run() {
        // While the snapshot runs on this worker, a task queued behind it is
        // picked up by another thread.
        let (tx, rx) = std::sync::mpsc::channel();
        let r = tokio::spawn(async move {
            cpu_bound(|| {
                let other = tokio::spawn(async { 42 });
                let _ = tx.send(other);
                std::thread::sleep(std::time::Duration::from_millis(200));
            });
            snapshot_resume().mode()
        });
        let other = rx.recv().unwrap();
        let v = tokio::time::timeout(std::time::Duration::from_millis(150), other)
            .await
            .expect("other task ran while the CPU-bound section was busy")
            .unwrap();
        assert_eq!(v, 42);
        assert_eq!(r.await.unwrap(), ResumeMode::Snapshot);
    }

    #[test]
    fn push_returns_offsets() {
        let mut c = PaneCore::new(10, 3, 100, 10);
        assert_eq!(c.push(b"abc"), 0);
        assert_eq!(c.push(b"de"), 3);
        assert_eq!(c.end(), 5);
    }

    #[test]
    fn resume_incremental_when_retained() {
        let mut c = PaneCore::new(10, 3, 100, 10);
        c.push(b"hello world");
        let r = c.resume(Some(6), usize::MAX);
        assert_eq!(
            r,
            Resume::Incremental {
                offset: 6,
                bytes: Bytes::from_static(b"world")
            }
        );
        assert_eq!(r.end_offset(), 11);
        assert_eq!(
            c.resume(Some(11), usize::MAX).mode(),
            ResumeMode::Incremental
        );
    }

    #[test]
    fn resume_snapshot_when_unknown_dropped_or_too_far() {
        let mut c = PaneCore::new(10, 3, 4, 10);
        c.push(b"abcdefgh");
        // No offset: fresh client.
        assert_eq!(c.resume(None, usize::MAX).mode(), ResumeMode::Snapshot);
        // Offset dropped from the 4-byte ring.
        assert_eq!(c.resume(Some(1), usize::MAX).mode(), ResumeMode::Snapshot);
        // Offset from the future (client of a previous daemon).
        assert_eq!(c.resume(Some(99), usize::MAX).mode(), ResumeMode::Snapshot);
        // Retained but further behind than allowed.
        assert_eq!(c.resume(Some(5), 2).mode(), ResumeMode::Snapshot);
        let r = c.resume(Some(5), 3);
        assert_eq!(r.mode(), ResumeMode::Incremental);
        assert_eq!(r.end_offset(), 8);
        // A snapshot is taken at the current end.
        assert_eq!(c.resume(None, 0).end_offset(), 8);
    }

    #[test]
    fn restored_core_shows_the_saved_screen_and_starts_at_base() {
        let mut old = PaneCore::new(20, 5, 1024, 10);
        old.push(b"before restart");
        let saved = old.snapshot().data;
        let mut c = PaneCore::with_init(
            20,
            5,
            1024,
            10,
            CoreInit {
                base: 1000,
                token: None,
                screen: Some(saved),
            },
        );
        assert_eq!(c.end(), 1000);
        assert_eq!(c.push(b"!"), 1000);
        let snap = c.snapshot();
        assert_eq!(snap.offset, 1001);
        assert!(String::from_utf8_lossy(&snap.data).contains("before restart!"));
        // Offsets of the earlier stream are not replayed.
        assert_eq!(c.resume(Some(14), usize::MAX).mode(), ResumeMode::Snapshot);
    }

    #[test]
    fn resize_reports_change() {
        let mut c = PaneCore::new(10, 3, 100, 10);
        assert!(!c.resize(10, 3));
        assert!(c.resize(20, 5));
        assert_eq!(c.size(), (20, 5));
        // Zero is clamped to 1.
        assert!(c.resize(0, 0));
        assert_eq!(c.size(), (1, 1));
    }
}
