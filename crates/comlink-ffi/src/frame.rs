//! What the UI draws: changed rows as runs of equally styled cells.

use comlink_core::TerminalState;

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum TermColor {
    Default,
    /// One of the 256 xterm colors.
    Indexed {
        index: u8,
    },
    Rgb {
        r: u8,
        g: u8,
        b: u8,
    },
}

impl From<vt100::Color> for TermColor {
    fn from(c: vt100::Color) -> Self {
        match c {
            vt100::Color::Default => TermColor::Default,
            vt100::Color::Idx(index) => TermColor::Indexed { index },
            vt100::Color::Rgb(r, g, b) => TermColor::Rgb { r, g, b },
        }
    }
}

/// Cells `col .. col + width` of a row, all with the same style.
///
/// Spans with more than one cell hold ASCII only, one character per cell,
/// so the UI can draw them as one string in a monospace font. Any other
/// character (box drawing, CJK, emoji) is a span of its own covering its
/// `width` cells (2 for double-width), for the UI to fit into the cells.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct Span {
    pub col: u32,
    pub width: u32,
    pub text: String,
    pub fg: TermColor,
    pub bg: TermColor,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: bool,
    pub inverse: bool,
}

/// One row to redraw. Cells not covered by a span are blank with default
/// colors.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FrameLine {
    pub row: u32,
    pub spans: Vec<Span>,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct Frame {
    pub cols: u32,
    pub rows: u32,
    /// Every row is included and everything must be redrawn.
    pub full: bool,
    pub lines: Vec<FrameLine>,
    pub cursor_row: u32,
    pub cursor_col: u32,
    /// False while the program hides it or the view is scrolled back.
    pub cursor_visible: bool,
    /// Lines scrolled back into the scrollback (0 = live screen).
    pub view_offset: u32,
    /// Terminal modes the keyboard handling needs.
    pub application_cursor: bool,
    pub application_keypad: bool,
    pub bracketed_paste: bool,
    pub alternate_screen: bool,
    /// The program asked for mouse events (it then scrolls by itself on
    /// wheel events), and whether in SGR encoding (mode 1006).
    pub mouse_reporting: bool,
    pub mouse_sgr: bool,
}

#[derive(PartialEq)]
struct Style {
    fg: vt100::Color,
    bg: vt100::Color,
    bold: bool,
    dim: bool,
    italic: bool,
    underline: bool,
    inverse: bool,
}

impl Style {
    fn of(cell: &vt100::Cell) -> Self {
        Style {
            fg: cell.fgcolor(),
            bg: cell.bgcolor(),
            bold: cell.bold(),
            dim: cell.dim(),
            italic: cell.italic(),
            underline: cell.underline(),
            inverse: cell.inverse(),
        }
    }

    fn span(&self, col: u16, width: u16, text: String) -> Span {
        Span {
            col: col.into(),
            width: width.into(),
            text,
            fg: self.fg.into(),
            bg: self.bg.into(),
            bold: self.bold,
            dim: self.dim,
            italic: self.italic,
            underline: self.underline,
            inverse: self.inverse,
        }
    }
}

/// Spans of row `row`. Blank cells in the default style at the end of the
/// row are left out.
pub(crate) fn row_spans(screen: &vt100::Screen, row: u16) -> Vec<Span> {
    let (_, cols) = screen.size();
    let mut spans = Vec::new();
    let mut run: Option<(Style, u16, u16, String)> = None;
    let flush = |run: &mut Option<(Style, u16, u16, String)>, spans: &mut Vec<Span>| {
        if let Some((style, col, width, text)) = run.take() {
            spans.push(style.span(col, width, text));
        }
    };
    for col in 0..cols.get() {
        let Some(cell) = screen.cell(row, col) else {
            break;
        };
        if cell.is_wide_continuation() {
            continue;
        }
        let style = Style::of(cell);
        let text = if cell.has_contents() {
            cell.contents()
        } else {
            " "
        };
        if cell.is_wide() || !text.is_ascii() {
            flush(&mut run, &mut spans);
            let width = if cell.is_wide() { 2 } else { 1 };
            spans.push(style.span(col, width, text.to_string()));
            continue;
        }
        match &mut run {
            Some((s, _, width, t)) if *s == style => {
                *width += 1;
                t.push_str(text);
            }
            _ => {
                flush(&mut run, &mut spans);
                run = Some((style, col, 1, text.to_string()));
            }
        }
    }
    flush(&mut run, &mut spans);
    // Trailing blanks in the default style need not be drawn.
    if let Some(last) = spans.last_mut() {
        let plain = last.fg == TermColor::Default
            && last.bg == TermColor::Default
            && !last.inverse
            && !last.underline;
        if plain && last.width as usize == last.text.len() {
            let kept = last.text.trim_end_matches(' ').len();
            if kept == 0 {
                spans.pop();
            } else {
                last.text.truncate(kept);
                last.width = kept as u32;
            }
        }
    }
    spans
}

/// Rows changed since the previous call, with the cursor and modes.
pub(crate) fn take_frame(state: &mut TerminalState) -> Frame {
    let damage = state.take_damage();
    let view_offset = state.view_offset();
    let screen = state.screen();
    let (rows, cols) = screen.size();
    let changed: Vec<u16> = if damage.full {
        (0..rows.get()).collect()
    } else {
        damage.rows
    };
    let lines = changed
        .into_iter()
        .map(|row| FrameLine {
            row: row.into(),
            spans: row_spans(screen, row),
        })
        .collect();
    Frame {
        cols: cols.get().into(),
        rows: rows.get().into(),
        full: damage.full,
        lines,
        cursor_row: damage.cursor.0.into(),
        cursor_col: damage.cursor.1.into(),
        cursor_visible: damage.cursor_visible && view_offset == 0,
        view_offset: view_offset as u32,
        application_cursor: screen.application_cursor(),
        application_keypad: screen.application_keypad(),
        bracketed_paste: screen.bracketed_paste(),
        alternate_screen: screen.alternate_screen(),
        mouse_reporting: screen.mouse_protocol_mode() != vt100::MouseProtocolMode::None,
        mouse_sgr: screen.mouse_protocol_encoding() == vt100::MouseProtocolEncoding::Sgr,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spans(input: &[u8]) -> Vec<Span> {
        let mut t = TerminalState::new(12, 2);
        t.process(input);
        row_spans(t.screen(), 0)
    }

    #[test]
    fn runs_split_on_style_and_drop_trailing_blanks() {
        let s = spans(b"ab\x1b[31mcd\x1b[m e");
        let summary: Vec<(u32, u32, &str, TermColor)> = s
            .iter()
            .map(|s| (s.col, s.width, s.text.as_str(), s.fg))
            .collect();
        assert_eq!(
            summary,
            vec![
                (0, 2, "ab", TermColor::Default),
                (2, 2, "cd", TermColor::Indexed { index: 1 }),
                (4, 2, " e", TermColor::Default),
            ]
        );
    }

    #[test]
    fn wide_characters_get_their_own_span() {
        let s = spans("a日本b".as_bytes());
        let summary: Vec<(u32, u32, &str)> = s
            .iter()
            .map(|s| (s.col, s.width, s.text.as_str()))
            .collect();
        assert_eq!(
            summary,
            vec![(0, 1, "a"), (1, 2, "日"), (3, 2, "本"), (5, 1, "b")]
        );
    }

    #[test]
    fn non_ascii_narrow_characters_get_their_own_span() {
        let s = spans("ab─│é".as_bytes());
        let summary: Vec<(u32, u32, &str)> = s
            .iter()
            .map(|s| (s.col, s.width, s.text.as_str()))
            .collect();
        assert_eq!(
            summary,
            vec![(0, 2, "ab"), (2, 1, "─"), (3, 1, "│"), (4, 1, "é")]
        );
    }

    #[test]
    fn colored_blanks_are_kept() {
        let s = spans(b"x\x1b[44m  \x1b[m");
        assert_eq!(s.len(), 2);
        assert_eq!(s[1].bg, TermColor::Indexed { index: 4 });
        assert_eq!(s[1].width, 2);
        assert!(spans(b"").is_empty());
    }

    #[test]
    fn frames_report_full_then_changed_rows_and_modes() {
        let mut t = TerminalState::new(10, 3);
        let f = take_frame(&mut t);
        assert!(f.full);
        assert_eq!(f.lines.len(), 3);
        t.process(b"\r\n\x1b[?1h\x1b[?2004hhi");
        let f = take_frame(&mut t);
        assert!(!f.full);
        assert_eq!(f.lines.len(), 1);
        assert_eq!(f.lines[0].row, 1);
        assert_eq!((f.cursor_row, f.cursor_col), (1, 2));
        assert!(f.application_cursor && f.bracketed_paste && f.cursor_visible);
        assert!(take_frame(&mut t).lines.is_empty());
    }

    #[test]
    fn frames_report_mouse_modes() {
        let mut t = TerminalState::new(10, 2);
        let f = take_frame(&mut t);
        assert!(!f.mouse_reporting && !f.mouse_sgr);
        t.process(b"\x1b[?1049h\x1b[?1000h\x1b[?1006h");
        let f = take_frame(&mut t);
        assert!(f.alternate_screen && f.mouse_reporting && f.mouse_sgr);
    }

    #[test]
    fn scrolled_back_view_hides_the_cursor() {
        let mut t = TerminalState::new(10, 2);
        t.process(b"1\r\n2\r\n3\r\n4");
        take_frame(&mut t);
        t.set_view_offset(2);
        let f = take_frame(&mut t);
        assert_eq!(f.view_offset, 2);
        assert!(!f.cursor_visible);
        assert_eq!(f.lines.len(), 2);
        assert_eq!(f.lines[0].spans[0].text, "1");
    }
}
