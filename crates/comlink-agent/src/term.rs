//! Server-side terminal model used to build snapshots (DESIGN.md §5.2).

use std::collections::VecDeque;
use std::num::NonZeroU16;

use comlink_proto::Snapshot;
use vt100::capture::{BasicFormattedCaptureState, RowContents};
use vt100::{Callbacks, Screen};

/// Server-side terminal model.
///
/// The vt100 parser runs without scrollback of its own: with scrollback it
/// allocates a full-width row for every line that scrolls off, which
/// limited output to about 12.5 MiB/s at 200 columns (#20). Instead,
/// [`Scrollback`] receives each row as it leaves the screen and keeps it as
/// formatted text, which is what a snapshot sends anyway.
pub struct TermModel {
    parser: vt100::Parser<Scrollback>,
}

/// Rows that scrolled off the main screen, oldest first, each as SGR
/// sequences and text starting from default attributes.
struct Scrollback {
    lines: VecDeque<String>,
    capacity: usize,
}

impl Callbacks for Scrollback {
    fn on_scroll(&mut self, contents: RowContents<'_>, alternate_screen: bool) {
        // The alternate screen has no scrollback (as in xterm).
        if alternate_screen || self.capacity == 0 {
            return;
        }
        let mut line = if self.lines.len() >= self.capacity {
            let mut old = self.lines.pop_front().unwrap_or_default();
            old.clear();
            old
        } else {
            String::new()
        };
        let mut state = BasicFormattedCaptureState::new();
        // Writing to a String cannot fail.
        let _ = contents.write_formatted_basic(&mut line, &mut state);
        self.lines.push_back(line);
    }
}

fn nz(v: u16) -> NonZeroU16 {
    NonZeroU16::new(v).unwrap_or(NonZeroU16::MIN)
}

impl TermModel {
    pub fn new(cols: u16, rows: u16, scrollback_lines: usize) -> Self {
        let sink = Scrollback {
            lines: VecDeque::new(),
            capacity: scrollback_lines,
        };
        Self {
            parser: vt100::Parser::new_with_callbacks(nz(rows), nz(cols), 0, sink),
        }
    }

    pub fn process(&mut self, bytes: &[u8]) {
        self.parser.process(bytes);
    }

    pub fn resize(&mut self, cols: u16, rows: u16) {
        self.parser.set_size(nz(rows), nz(cols));
    }

    pub fn size(&self) -> (u16, u16) {
        let (rows, cols) = self.parser.screen().size();
        (cols.get(), rows.get())
    }

    #[cfg(test)]
    pub fn screen(&self) -> &Screen {
        self.parser.screen()
    }

    /// Escape sequences that rebuild scrollback + screen on a reset terminal.
    ///
    /// Layout of the produced stream:
    /// 1. `ESC c` (full reset).
    /// 2. Each retained scrollback line followed by CRLF, then `rows - 1`
    ///    extra CRLFs so that exactly those lines scroll off the screen into
    ///    the receiving terminal's scrollback.
    /// 3. `ESC [?1049h` if the alternate screen is active.
    /// 4. `vt100::Screen::state_formatted()` (clears the visible screen, then
    ///    draws cells, cursor and input modes).
    ///
    /// Known limitation: while the alternate screen is active, the main
    /// screen contents underneath it are not transferred.
    pub fn snapshot(&mut self, offset: u64) -> Snapshot {
        let (cols, rows) = self.size();
        let lines = &self.parser.callbacks().lines;
        let screen: &Screen = self.parser.screen();
        let state = screen.state_formatted();
        let mut out = Vec::with_capacity(
            lines.iter().map(|l| l.len() + 5).sum::<usize>() + rows as usize * 2 + state.len() + 16,
        );
        out.extend_from_slice(b"\x1bc");
        for line in lines {
            out.extend_from_slice(line.as_bytes());
            out.extend_from_slice(b"\x1b[m\r\n");
        }
        if !lines.is_empty() {
            for _ in 1..rows {
                out.extend_from_slice(b"\r\n");
            }
        }
        if screen.alternate_screen() {
            out.extend_from_slice(b"\x1b[?1049h");
        }
        out.extend_from_slice(state.as_bytes());

        Snapshot {
            offset,
            cols,
            rows,
            data: out,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn replay(snapshot: &Snapshot, scrollback: usize) -> vt100::Parser {
        let mut p = vt100::Parser::new(nz(snapshot.rows), nz(snapshot.cols), scrollback);
        p.process(&snapshot.data);
        p
    }

    fn scrollback_text(p: &mut vt100::Parser) -> Vec<String> {
        let (rows, cols) = p.screen().size();
        let screen = p.screen_mut();
        screen.set_scrollback(usize::MAX);
        let total = screen.scrollback();
        let mut out = Vec::new();
        let mut view = total;
        while view > 0 {
            screen.set_scrollback(view);
            let take = view.min(rows.get() as usize);
            out.extend(screen.rows(0, cols.get()).take(take));
            view -= take;
        }
        screen.set_scrollback(0);
        out
    }

    #[test]
    fn snapshot_reproduces_screen_and_cursor() {
        let mut t = TermModel::new(20, 5, 100);
        t.process(b"hello\r\n\x1b[1;31mred\x1b[m world\r\n$ ");
        let snap = t.snapshot(42);
        assert_eq!(snap.offset, 42);
        let p = replay(&snap, 100);
        assert_eq!(p.screen().contents(), t.screen().contents());
        assert_eq!(p.screen().cursor_position(), t.screen().cursor_position());
        assert_eq!(
            p.screen().cell(1, 0).unwrap().fgcolor(),
            vt100::Color::Idx(1)
        );
        assert!(p.screen().cell(1, 0).unwrap().bold());
    }

    #[test]
    fn snapshot_reproduces_scrollback() {
        let mut t = TermModel::new(10, 3, 100);
        for i in 0..8 {
            t.process(format!("line{i}\r\n").as_bytes());
        }
        let mut p = replay(&t.snapshot(0), 100);
        assert_eq!(p.screen().contents(), t.screen().contents());
        let expected: Vec<String> = (0..6).map(|i| format!("line{i}")).collect();
        assert_eq!(scrollback_text(&mut p), expected);
    }

    #[test]
    fn scrollback_keeps_the_newest_lines_with_attributes() {
        let mut t = TermModel::new(10, 3, 4);
        for i in 0..12 {
            t.process(format!("\x1b[32mg{i}\x1b[m n\r\n").as_bytes());
        }
        let mut p = replay(&t.snapshot(0), 100);
        // 10 lines left the 3-row screen (rows 10, 11 and the cursor row stay).
        let expected: Vec<String> = (6..10).map(|i| format!("g{i} n")).collect();
        assert_eq!(scrollback_text(&mut p), expected);
        let screen = p.screen_mut();
        screen.set_scrollback(4);
        assert_eq!(screen.cell(0, 0).unwrap().fgcolor(), vt100::Color::Idx(2));
        assert_eq!(screen.cell(0, 3).unwrap().fgcolor(), vt100::Color::Default);
    }

    #[test]
    fn alternate_screen_output_stays_out_of_scrollback() {
        let mut t = TermModel::new(10, 3, 100);
        t.process(b"main\r\n");
        t.process(b"\x1b[?1049h");
        for i in 0..10 {
            t.process(format!("alt{i}\r\n").as_bytes());
        }
        t.process(b"\x1b[?1049l");
        let mut p = replay(&t.snapshot(0), 100);
        assert!(scrollback_text(&mut p).is_empty());
        assert!(p.screen().contents().starts_with("main"));
    }

    #[test]
    fn shrinking_the_screen_moves_rows_to_scrollback() {
        let mut t = TermModel::new(10, 4, 100);
        t.process(b"a\r\nb\r\nc\r\nd");
        t.resize(10, 2);
        let mut p = replay(&t.snapshot(0), 100);
        assert_eq!(scrollback_text(&mut p), vec!["a", "b"]);
        assert_eq!(p.screen().contents(), "c\nd");
    }

    #[test]
    fn snapshot_restores_alternate_screen_and_modes() {
        let mut t = TermModel::new(10, 3, 100);
        t.process(b"\x1b[?1049h\x1b[?1hfull");
        let p = replay(&t.snapshot(0), 100);
        assert!(p.screen().alternate_screen());
        assert!(p.screen().application_cursor());
        assert_eq!(p.screen().contents(), "full");
    }

    #[test]
    fn snapshot_after_resize() {
        let mut t = TermModel::new(10, 3, 100);
        t.process(b"abc");
        t.resize(30, 10);
        let snap = t.snapshot(0);
        assert_eq!((snap.cols, snap.rows), (30, 10));
        assert_eq!(replay(&snap, 0).screen().contents(), "abc");
    }
}
