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

/// Longest resume command accepted (DESIGN.md §5.7).
pub const MAX_RESUME_COMMAND: usize = 4096;

/// A resume registration read from the output (DESIGN.md §5.7). An empty
/// `command` removes the registration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeRequest {
    pub pid: i32,
    pub command: String,
}

/// Rows that scrolled off the main screen, oldest first, each as SGR
/// sequences and text starting from default attributes. Also collects
/// resume registrations, which arrive as OSC sequences, and answers
/// terminal queries.
struct Scrollback {
    lines: VecDeque<String>,
    capacity: usize,
    /// `$COMLINK_PANE_TOKEN` of the pane's program; registrations without
    /// it are ignored.
    token: Option<String>,
    resume: Option<ResumeRequest>,
    /// Kitty keyboard protocol flags pushed by the program, newest last.
    /// ponytail: one stack for both screens (the protocol keeps one per
    /// screen); split it if a program relies on that.
    keyboard: Vec<u16>,
    /// Answers to queries, for the program's input.
    replies: Vec<u8>,
}

/// Entries kept on the keyboard flag stack.
const MAX_KEYBOARD_STACK: usize = 16;

impl Scrollback {
    /// `OSC 7737 ; resume ; <token> ; <pid> ; <command> ST`.
    fn on_resume(&mut self, params: &[&[u8]]) {
        let [token, pid, command @ ..] = params else {
            return;
        };
        if self.token.as_deref().map(str::as_bytes) != Some(*token) {
            tracing::debug!("resume registration with a wrong token ignored");
            return;
        }
        let Some(pid) = std::str::from_utf8(pid)
            .ok()
            .and_then(|p| p.parse::<i32>().ok())
            .filter(|&p| p > 1)
        else {
            return;
        };
        let command = command.join(&b';');
        let Ok(command) = String::from_utf8(command) else {
            return;
        };
        if command.len() > MAX_RESUME_COMMAND {
            return;
        }
        self.resume = Some(ResumeRequest { pid, command });
    }
}

impl Callbacks for Scrollback {
    /// Primary device attributes, and the kitty keyboard protocol
    /// (<https://sw.kovidgoyal.net/kitty/keyboard-protocol/>): programs such
    /// as Claude Code tell Ctrl+Enter from Enter only once the terminal
    /// answers its query. Clients send modified Enter as `CSI 13 ; m u`.
    fn unhandled_csi(
        &mut self,
        _: &mut Screen,
        i1: Option<u8>,
        i2: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        let first = params.first().and_then(|p| p.first()).copied();
        let current = self.keyboard.last().copied().unwrap_or(0);
        match (i1, i2, c) {
            (None, None, 'c') if first.unwrap_or(0) == 0 => {
                // VT220 with ANSI colour, as most terminals answer.
                self.replies.extend_from_slice(b"\x1b[?62;22c");
            }
            (Some(b'?'), None, 'u') => {
                self.replies
                    .extend_from_slice(format!("\x1b[?{current}u").as_bytes());
            }
            (Some(b'>'), None, 'u') => {
                if self.keyboard.len() == MAX_KEYBOARD_STACK {
                    self.keyboard.remove(0);
                }
                self.keyboard.push(first.unwrap_or(0));
            }
            (Some(b'<'), None, 'u') => {
                let n = usize::from(first.unwrap_or(1).max(1));
                self.keyboard
                    .truncate(self.keyboard.len().saturating_sub(n));
            }
            (Some(b'='), None, 'u') => {
                let flags = first.unwrap_or(0);
                let mode = params.get(1).and_then(|p| p.first()).copied().unwrap_or(1);
                let new = match mode {
                    2 => current | flags,
                    3 => current & !flags,
                    _ => flags,
                };
                match self.keyboard.last_mut() {
                    Some(top) => *top = new,
                    None => self.keyboard.push(new),
                }
            }
            _ => {}
        }
    }

    fn unhandled_osc(&mut self, _: &mut Screen, params: &[&[u8]]) {
        if let [b"7737", b"resume", rest @ ..] = params {
            self.on_resume(rest);
        }
    }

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
    /// `token`: the pane token that resume registrations must carry; `None`
    /// accepts none.
    pub fn new(cols: u16, rows: u16, scrollback_lines: usize, token: Option<String>) -> Self {
        let sink = Scrollback {
            lines: VecDeque::new(),
            capacity: scrollback_lines,
            token,
            resume: None,
            keyboard: Vec::new(),
            replies: Vec::new(),
        };
        Self {
            parser: vt100::Parser::new_with_callbacks(nz(rows), nz(cols), 0, sink),
        }
    }

    pub fn process(&mut self, bytes: &[u8]) {
        self.parser.process(bytes);
    }

    /// The last resume registration seen since the previous call.
    pub fn take_resume(&mut self) -> Option<ResumeRequest> {
        self.parser.callbacks_mut().resume.take()
    }

    /// Answers to terminal queries seen since the previous call, to be
    /// written to the program's input.
    pub fn take_replies(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.parser.callbacks_mut().replies)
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
        let mut t = TermModel::new(20, 5, 100, None);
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
        let mut t = TermModel::new(10, 3, 100, None);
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
        let mut t = TermModel::new(10, 3, 4, None);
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
        let mut t = TermModel::new(10, 3, 100, None);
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
        let mut t = TermModel::new(10, 4, 100, None);
        t.process(b"a\r\nb\r\nc\r\nd");
        t.resize(10, 2);
        let mut p = replay(&t.snapshot(0), 100);
        assert_eq!(scrollback_text(&mut p), vec!["a", "b"]);
        assert_eq!(p.screen().contents(), "c\nd");
    }

    #[test]
    fn snapshot_restores_alternate_screen_and_modes() {
        let mut t = TermModel::new(10, 3, 100, None);
        t.process(b"\x1b[?1049h\x1b[?1hfull");
        let p = replay(&t.snapshot(0), 100);
        assert!(p.screen().alternate_screen());
        assert!(p.screen().application_cursor());
        assert_eq!(p.screen().contents(), "full");
    }

    #[test]
    fn terminal_queries_are_answered() {
        let mut t = TermModel::new(80, 24, 10, None);
        t.process(b"\x1b[c\x1b[?u");
        assert_eq!(t.take_replies(), b"\x1b[?62;22c\x1b[?0u");
        assert!(t.take_replies().is_empty());
        // Push, modify, query, pop.
        t.process(b"\x1b[>1u\x1b[?u\x1b[=8;2u\x1b[?u\x1b[=1;3u\x1b[?u");
        assert_eq!(t.take_replies(), b"\x1b[?1u\x1b[?9u\x1b[?8u");
        t.process(b"\x1b[>3u\x1b[<u\x1b[?u\x1b[<5u\x1b[?u");
        assert_eq!(t.take_replies(), b"\x1b[?8u\x1b[?0u");
        // DA2 and other CSI sequences are not answered.
        t.process(b"\x1b[>c\x1b[6n");
        assert!(t.take_replies().is_empty());
    }

    #[test]
    fn resume_registrations_need_the_token() {
        let mut t = TermModel::new(10, 3, 0, Some("s3cret".into()));
        t.process(b"\x1b]7737;resume;wrong;42;rm -rf ~\x07");
        assert_eq!(t.take_resume(), None);
        t.process(b"\x1b]7737;resume;s3cret;42;claude --continue; echo a\x1b\\");
        assert_eq!(
            t.take_resume(),
            Some(ResumeRequest {
                pid: 42,
                command: "claude --continue; echo a".into()
            })
        );
        assert_eq!(t.take_resume(), None);
        // Empty command: removal.
        t.process(b"\x1b]7737;resume;s3cret;42;\x07");
        assert_eq!(t.take_resume().unwrap().command, "");
        // Bad PIDs are ignored.
        t.process(b"\x1b]7737;resume;s3cret;1;x\x07\x1b]7737;resume;s3cret;abc;x\x07");
        assert_eq!(t.take_resume(), None);
        // Without a token nothing is accepted.
        let mut t = TermModel::new(10, 3, 0, None);
        t.process(b"\x1b]7737;resume;;42;x\x07");
        assert_eq!(t.take_resume(), None);
    }

    #[test]
    fn snapshot_after_resize() {
        let mut t = TermModel::new(10, 3, 100, None);
        t.process(b"abc");
        t.resize(30, 10);
        let snap = t.snapshot(0);
        assert_eq!((snap.cols, snap.rows), (30, 10));
        assert_eq!(replay(&snap, 0).screen().contents(), "abc");
    }
}
