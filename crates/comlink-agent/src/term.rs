//! Server-side terminal model used to build snapshots (DESIGN.md §5.2).

use std::num::NonZeroU16;

use comlink_proto::Snapshot;

pub struct TermModel {
    parser: vt100::Parser,
}

fn nz(v: u16) -> NonZeroU16 {
    NonZeroU16::new(v).unwrap_or(NonZeroU16::MIN)
}

impl TermModel {
    pub fn new(cols: u16, rows: u16, scrollback_lines: usize) -> Self {
        Self {
            parser: vt100::Parser::new(nz(rows), nz(cols), scrollback_lines),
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
    pub fn screen(&self) -> &vt100::Screen {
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
        let mut out = String::from("\x1bc");

        let screen = self.parser.screen_mut();
        let prev_view = screen.scrollback();
        screen.set_scrollback(usize::MAX);
        let total = screen.scrollback();
        let mut lines = 0usize;
        let mut view = total;
        while view > 0 {
            screen.set_scrollback(view);
            let take = view.min(rows as usize);
            for line in screen.rows_formatted(0, cols).take(take) {
                out.push_str(&line);
                out.push_str("\x1b[m\r\n");
                lines += 1;
            }
            view -= take;
        }
        screen.set_scrollback(0);
        if lines > 0 {
            for _ in 1..rows {
                out.push_str("\r\n");
            }
        }

        if screen.alternate_screen() {
            out.push_str("\x1b[?1049h");
        }
        out.push_str(&screen.state_formatted());
        screen.set_scrollback(prev_view);

        Snapshot {
            offset,
            cols,
            rows,
            data: out.into_bytes(),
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
