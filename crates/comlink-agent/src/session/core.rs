//! Output history of one session, independent of how the bytes are produced
//! (DESIGN.md §5.1–§5.3).
//!
//! `SessionCore` owns the ring buffer and the server-side terminal model and
//! decides how a client at a given offset is brought up to date. It does no
//! I/O and holds no locks; the session actor owns it exclusively.

use bytes::Bytes;
use comlink_proto::{ResumeMode, Snapshot};

use crate::ring::RingBuffer;
use crate::term::TermModel;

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

pub struct SessionCore {
    ring: RingBuffer,
    term: TermModel,
}

impl SessionCore {
    pub fn new(cols: u16, rows: u16, scrollback_bytes: usize, snapshot_lines: usize) -> Self {
        Self {
            ring: RingBuffer::new(scrollback_bytes),
            term: TermModel::new(cols.max(1), rows.max(1), snapshot_lines),
        }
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
        let (cols, rows) = (cols.max(1), rows.max(1));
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
            None => Resume::Snapshot(self.term.snapshot(end)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn push_returns_offsets() {
        let mut c = SessionCore::new(10, 3, 100, 10);
        assert_eq!(c.push(b"abc"), 0);
        assert_eq!(c.push(b"de"), 3);
        assert_eq!(c.end(), 5);
    }

    #[test]
    fn resume_incremental_when_retained() {
        let mut c = SessionCore::new(10, 3, 100, 10);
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
        let mut c = SessionCore::new(10, 3, 4, 10);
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
    fn resize_reports_change() {
        let mut c = SessionCore::new(10, 3, 100, 10);
        assert!(!c.resize(10, 3));
        assert!(c.resize(20, 5));
        assert_eq!(c.size(), (20, 5));
        // Zero is clamped to 1.
        assert!(c.resize(0, 0));
        assert_eq!(c.size(), (1, 1));
    }
}
