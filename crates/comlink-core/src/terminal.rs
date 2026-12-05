use std::num::NonZeroU16;

use comlink_proto::{Snapshot, clamp_size};

use crate::Error;

const SCROLLBACK_LINES: usize = 10_000;

fn nz(v: u16) -> NonZeroU16 {
    NonZeroU16::new(v).unwrap_or(NonZeroU16::MIN)
}

/// `(rows, cols)` for vt100, clamped (#37).
fn dims(cols: u16, rows: u16) -> (NonZeroU16, NonZeroU16) {
    let (cols, rows) = clamp_size(cols, rows);
    (nz(rows), nz(cols))
}

/// Resume position of one attached session: which output offset comes next.
///
/// De-duplicates replayed output and detects gaps; independent of whether
/// the output is rendered by a [`TerminalState`] or passed through raw.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct OffsetTracker {
    /// `None` before the first snapshot/output (forces a snapshot resume).
    offset: Option<u64>,
}

impl OffsetTracker {
    pub fn offset(&self) -> Option<u64> {
        self.offset
    }

    /// A snapshot at `offset` replaces all previous state.
    pub fn reset(&mut self, offset: u64) {
        self.offset = Some(offset);
    }

    /// The part of `bytes` (starting at `offset`) not seen yet.
    ///
    /// Output before the first snapshot is accepted as the starting point.
    /// Returns `Err(OutputGap)` if bytes are missing; the caller should
    /// re-attach with [`offset`](Self::offset).
    pub fn accept<'a>(&mut self, offset: u64, bytes: &'a [u8]) -> Result<&'a [u8], Error> {
        let have = self.offset.unwrap_or(offset);
        if offset > have {
            return Err(Error::OutputGap { have, got: offset });
        }
        let end = offset + bytes.len() as u64;
        if end <= have && self.offset.is_some() {
            return Ok(&[]);
        }
        self.offset = Some(end);
        Ok(&bytes[(have - offset) as usize..])
    }
}

/// Rows of the screen that changed since the last [`TerminalState::take_damage`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Damage {
    /// Everything must be redrawn (reset, resize or first call).
    pub full: bool,
    /// Changed visible rows, ascending. Empty when `full`.
    pub rows: Vec<u16>,
    /// Cursor position `(row, col)` and visibility now.
    pub cursor: (u16, u16),
    pub cursor_visible: bool,
}

/// Client-side terminal model for UIs that render cells themselves.
///
/// Feed it with [`reset`](Self::reset) and [`process`](Self::process); a UI
/// asks for [`take_damage`](Self::take_damage) once per frame and redraws
/// only the rows it reports.
pub struct TerminalState {
    parser: vt100::Parser,
    /// Visible rows as last reported by `take_damage`.
    drawn: Vec<String>,
    full_redraw: bool,
}

impl TerminalState {
    pub fn new(cols: u16, rows: u16) -> Self {
        Self {
            parser: {
                let (rows, cols) = dims(cols, rows);
                vt100::Parser::new(rows, cols, SCROLLBACK_LINES)
            },
            drawn: Vec::new(),
            full_redraw: true,
        }
    }

    pub fn screen(&self) -> &vt100::Screen {
        self.parser.screen()
    }

    /// `(cols, rows)`.
    pub fn size(&self) -> (u16, u16) {
        let (rows, cols) = self.parser.screen().size();
        (cols.get(), rows.get())
    }

    pub fn resize(&mut self, cols: u16, rows: u16) {
        let (rows, cols) = dims(cols, rows);
        self.parser.set_size(rows, cols);
        self.full_redraw = true;
    }

    /// Replace the state with a snapshot, keeping the local size.
    pub fn reset(&mut self, snapshot: &Snapshot) {
        let (rows, cols) = self.parser.screen().size();
        let (snap_rows, snap_cols) = dims(snapshot.cols, snapshot.rows);
        self.parser = vt100::Parser::new(snap_rows, snap_cols, SCROLLBACK_LINES);
        self.parser.process(&snapshot.data);
        if (rows, cols) != (snap_rows, snap_cols) {
            self.parser.set_size(rows, cols);
        }
        self.full_redraw = true;
    }

    pub fn process(&mut self, bytes: &[u8]) {
        self.parser.process(bytes);
    }

    /// Show the screen `lines` lines back in the scrollback (0 = live
    /// screen). Clamped to the scrollback length; returns the offset now
    /// shown. While scrolled back, new output keeps the view where it is.
    pub fn set_view_offset(&mut self, lines: usize) -> usize {
        let screen = self.parser.screen_mut();
        screen.set_scrollback(lines);
        screen.scrollback()
    }

    /// Lines currently scrolled back (see [`set_view_offset`](Self::set_view_offset)).
    pub fn view_offset(&self) -> usize {
        self.parser.screen().scrollback()
    }

    /// What changed on the visible screen since the previous call.
    pub fn take_damage(&mut self) -> Damage {
        let screen = self.parser.screen();
        let (_, cols) = screen.size();
        let now: Vec<String> = screen.rows_formatted(0, cols.get()).collect();
        let full = self.full_redraw || now.len() != self.drawn.len();
        let rows = if full {
            Vec::new()
        } else {
            (0..now.len())
                .filter(|&i| now[i] != self.drawn[i])
                .map(|i| i as u16)
                .collect()
        };
        let cursor = screen.cursor_position();
        let cursor_visible = !screen.hide_cursor();
        self.drawn = now;
        self.full_redraw = false;
        Damage {
            full,
            rows,
            cursor,
            cursor_visible,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use comlink_proto::{MAX_COLS, MAX_ROWS};

    #[test]
    fn sizes_are_clamped() {
        let mut t = TerminalState::new(u16::MAX, u16::MAX);
        assert_eq!(t.size(), (MAX_COLS, MAX_ROWS));
        t.resize(80, 24);
        let snapshot = Snapshot {
            offset: 0,
            cols: u16::MAX,
            rows: u16::MAX,
            data: b"\x1bchi".to_vec(),
        };
        t.reset(&snapshot);
        assert_eq!(t.size(), (80, 24));
        assert_eq!(t.screen().contents(), "hi");
    }

    #[test]
    fn tracker_dedupes_and_detects_gaps() {
        let mut t = OffsetTracker::default();
        assert_eq!(t.accept(0, b"abc").unwrap(), b"abc");
        assert_eq!(t.accept(1, b"bcde").unwrap(), b"de");
        assert_eq!(t.accept(0, b"ab").unwrap(), b"");
        assert!(matches!(
            t.accept(9, b"x"),
            Err(Error::OutputGap { have: 5, got: 9 })
        ));
        assert_eq!(t.offset(), Some(5));
        t.reset(100);
        assert_eq!(t.accept(100, b"!").unwrap(), b"!");
        assert_eq!(t.offset(), Some(101));
    }

    #[test]
    fn snapshot_resets_terminal() {
        let mut t = TerminalState::new(20, 5);
        t.process(b"old");
        let snap = Snapshot {
            offset: 100,
            cols: 20,
            rows: 5,
            data: b"\x1bcnew".to_vec(),
        };
        t.reset(&snap);
        assert_eq!(t.screen().contents(), "new");
        t.process(b"!");
        assert_eq!(t.screen().contents(), "new!");
    }

    #[test]
    fn view_offset_scrolls_back_and_is_clamped() {
        let mut t = TerminalState::new(10, 2);
        t.process(b"a\r\nb\r\nc\r\nd");
        assert_eq!(t.view_offset(), 0);
        t.take_damage();
        assert_eq!(t.set_view_offset(1), 1);
        assert_eq!(t.screen().contents(), "b\nc");
        assert_eq!(t.take_damage().rows, vec![0, 1]);
        assert_eq!(t.set_view_offset(100), 2);
        assert_eq!(t.set_view_offset(0), 0);
        assert_eq!(t.screen().contents(), "c\nd");
    }

    #[test]
    fn damage_reports_changed_rows() {
        let mut t = TerminalState::new(10, 4);
        assert!(t.take_damage().full);
        t.process(b"a\r\n\r\nc");
        let d = t.take_damage();
        assert!(!d.full);
        assert_eq!(d.rows, vec![0, 2]);
        assert_eq!(d.cursor, (2, 1));
        assert!(t.take_damage().rows.is_empty());
        t.resize(12, 4);
        assert!(t.take_damage().full);
    }
}
