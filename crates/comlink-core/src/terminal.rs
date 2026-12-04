use std::num::NonZeroU16;

use comlink_proto::Snapshot;

use crate::Error;

const SCROLLBACK_LINES: usize = 10_000;

fn nz(v: u16) -> NonZeroU16 {
    NonZeroU16::new(v).unwrap_or(NonZeroU16::MIN)
}

/// Client-side terminal model and resume position.
pub struct TerminalState {
    parser: vt100::Parser,
    /// Offset of the next expected output byte; `None` before the first
    /// snapshot/output (forces a snapshot resume).
    offset: Option<u64>,
}

/// What applying a server message changed.
#[derive(Debug, PartialEq, Eq)]
pub enum Applied<'a> {
    /// Terminal was reset and `data` drawn (snapshot).
    Reset(&'a [u8]),
    /// New output bytes (already de-duplicated).
    Output(&'a [u8]),
    /// Output that was entirely already seen.
    Duplicate,
}

impl TerminalState {
    pub fn new(cols: u16, rows: u16) -> Self {
        Self {
            parser: vt100::Parser::new(nz(rows), nz(cols), SCROLLBACK_LINES),
            offset: None,
        }
    }

    pub fn offset(&self) -> Option<u64> {
        self.offset
    }

    pub fn screen(&self) -> &vt100::Screen {
        self.parser.screen()
    }

    pub fn resize(&mut self, cols: u16, rows: u16) {
        self.parser.set_size(nz(rows), nz(cols));
    }

    /// Forget the resume position, forcing a snapshot on next attach.
    pub fn invalidate(&mut self) {
        self.offset = None;
    }

    pub fn apply_snapshot<'a>(&mut self, snapshot: &'a Snapshot) -> Applied<'a> {
        let (rows, cols) = self.parser.screen().size();
        self.parser = vt100::Parser::new(nz(snapshot.rows), nz(snapshot.cols), SCROLLBACK_LINES);
        self.parser.process(&snapshot.data);
        if (rows.get(), cols.get()) != (snapshot.rows, snapshot.cols) {
            self.parser.set_size(rows, cols);
        }
        self.offset = Some(snapshot.offset);
        Applied::Reset(&snapshot.data)
    }

    /// Apply output starting at `offset`.
    ///
    /// Output before the first snapshot is accepted as the starting point.
    /// Returns `Err(OutputGap)` if bytes are missing; the caller should
    /// re-attach with [`offset`](Self::offset).
    pub fn apply_output<'a>(&mut self, offset: u64, bytes: &'a [u8]) -> Result<Applied<'a>, Error> {
        let have = self.offset.unwrap_or(offset);
        if offset > have {
            return Err(Error::OutputGap { have, got: offset });
        }
        let end = offset + bytes.len() as u64;
        if end <= have && self.offset.is_some() {
            return Ok(Applied::Duplicate);
        }
        let new = &bytes[(have - offset) as usize..];
        self.parser.process(new);
        self.offset = Some(end);
        Ok(Applied::Output(new))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dedupes_and_detects_gaps() {
        let mut t = TerminalState::new(20, 5);
        assert_eq!(t.apply_output(0, b"abc").unwrap(), Applied::Output(b"abc"));
        assert_eq!(t.apply_output(1, b"bcde").unwrap(), Applied::Output(b"de"));
        assert_eq!(t.apply_output(0, b"ab").unwrap(), Applied::Duplicate);
        assert!(matches!(
            t.apply_output(9, b"x"),
            Err(Error::OutputGap { have: 5, got: 9 })
        ));
        assert_eq!(t.offset(), Some(5));
        assert_eq!(t.screen().contents(), "abcde");
    }

    #[test]
    fn snapshot_resets_state() {
        let mut t = TerminalState::new(20, 5);
        t.apply_output(0, b"old").unwrap();
        let snap = Snapshot {
            offset: 100,
            cols: 20,
            rows: 5,
            data: b"\x1bcnew".to_vec(),
        };
        assert!(matches!(t.apply_snapshot(&snap), Applied::Reset(_)));
        assert_eq!(t.screen().contents(), "new");
        assert_eq!(t.offset(), Some(100));
        assert_eq!(t.apply_output(100, b"!").unwrap(), Applied::Output(b"!"));
        assert_eq!(t.screen().contents(), "new!");
    }
}
