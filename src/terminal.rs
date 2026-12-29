//! The terminal owns the VT parser and screen, but never the connection or the clipboard.
//! Each SSH session needs a fresh Terminal so partially received sequences cannot leak.
use std::{sync::mpsc, time::Instant};

use crate::settings::Theme;
use alacritty_terminal::{
    Term,
    event::{Event, EventListener},
    grid::{Dimensions, Scroll},
    term::{
        Config, MIN_COLUMNS, MIN_SCREEN_LINES, Osc52, TermMode, cell::Flags, color::Colors,
        point_to_viewport,
    },
    vte::ansi::{Color, CursorShape, Processor, Rgb},
};

struct Palette {
    fg: u32,
    bg: u32,
    cursor: u32,
    ansi: [u32; 16],
}

const TIDE: Palette = Palette {
    fg: 0xdce4f2,
    bg: 0x11151f,
    cursor: 0x6de0c0,
    ansi: [
        0x222737, 0xf38191, 0x76dba9, 0xf1c887, 0x82aeff, 0xc6a3f7, 0x72d5df, 0xdce4f2, 0x8493ab,
        0xff9aa7, 0x92efb8, 0xffda96, 0x9fc6ff, 0xdeb7ff, 0x8cebf1, 0xf8fbff,
    ],
};

const GRAPHITE: Palette = Palette {
    fg: 0xe9e7e4,
    bg: 0x191a1e,
    cursor: 0xbba4f9,
    ansi: [
        0x333238, 0xf28e91, 0xa4d6a0, 0xeac17a, 0x91b5ec, 0xc4aff6, 0x80cec9, 0xe9e7e4, 0xa09ca7,
        0xffada8, 0xbfe5b1, 0xfad59c, 0xb1cfff, 0xdec9ff, 0xa5e6dd, 0xfffcf9,
    ],
};

const DAYLIGHT: Palette = Palette {
    fg: 0x263347,
    bg: 0xf8fafc,
    cursor: 0x08766d,
    ansi: [
        0x172033, 0xb52b40, 0x176944, 0x895817, 0x235baa, 0x7542a0, 0x006973, 0x657186, 0x5b697e,
        0xcd2444, 0x087953, 0x9a5d00, 0x225fca, 0x8945ba, 0x00776f, 0x4c596b,
    ],
};

#[derive(Clone, Debug)]
pub struct Run {
    /// Zero-based column and width in terminal cells, not bytes or glyphs.
    pub col: usize,
    pub cells: usize,
    pub text: String,
    pub fg: u32,
    pub bg: u32,
    pub bold: bool,
}

#[derive(Clone, Debug)]
pub struct Screen {
    pub lines: Vec<Vec<Run>>,
    pub cursor: Option<(usize, usize)>,
}

struct Size {
    columns: usize,
    rows: usize,
}

impl Size {
    fn new(cols: u16, rows: u16) -> Self {
        Self {
            columns: usize::from(cols).max(MIN_COLUMNS),
            rows: usize::from(rows).max(MIN_SCREEN_LINES),
        }
    }
}

impl Dimensions for Size {
    fn columns(&self) -> usize {
        self.columns
    }
    fn screen_lines(&self) -> usize {
        self.rows
    }
    fn total_lines(&self) -> usize {
        self.rows
    }
}

struct Responses(mpsc::Sender<Event>);

impl EventListener for Responses {
    fn send_event(&self, event: Event) {
        // Explicit allowlist. In particular, never forward title, clipboard or link actions.
        if matches!(event, Event::PtyWrite(_) | Event::ColorRequest(..)) {
            let _ = self.0.send(event);
        }
    }
}

pub struct Terminal {
    parser: Processor,
    term: Term<Responses>,
    responses: mpsc::Receiver<Event>,
    palette: &'static Palette,
}

impl Terminal {
    pub fn new(cols: u16, rows: u16) -> Self {
        let (tx, rx) = mpsc::channel();
        let config = Config {
            scrolling_history: 10_000,
            osc52: Osc52::Disabled,
            ..Config::default()
        };
        Self {
            parser: Processor::new(),
            term: Term::new(config, &Size::new(cols, rows), Responses(tx)),
            responses: rx,
            palette: &TIDE,
        }
    }

    /// Existing cells retain their original color specifiers, including in scrollback.
    pub fn set_theme(&mut self, theme: Theme) {
        self.palette = match theme {
            Theme::Tide => &TIDE,
            Theme::Graphite => &GRAPHITE,
            Theme::Daylight => &DAYLIGHT,
        };
    }

    pub fn resize(&mut self, cols: u16, rows: u16) {
        self.term.resize(Size::new(cols, rows));
    }

    /// Use the same parser across packets. It buffers partial UTF-8, CSI, and OSC input.
    pub fn feed(&mut self, data: &[u8]) -> Vec<Vec<u8>> {
        self.finish_timed_out_update();
        self.parser.advance(&mut self.term, data);
        self.replies()
    }

    pub fn sync_deadline(&self) -> Option<Instant> {
        self.parser.sync_timeout().sync_timeout()
    }

    /// A missing synchronized-output terminator (DEC 2026)
    /// must not leave a full-screen application permanently frozen.
    pub fn flush_expired(&mut self) -> (bool, Vec<Vec<u8>>) {
        let changed = self.finish_timed_out_update();
        (changed, self.replies())
    }

    fn finish_timed_out_update(&mut self) -> bool {
        if self
            .parser
            .sync_timeout()
            .sync_timeout()
            .is_some_and(|end| end <= Instant::now())
        {
            self.parser.stop_sync(&mut self.term);
            true
        } else {
            false
        }
    }

    fn replies(&self) -> Vec<Vec<u8>> {
        self.responses
            .try_iter()
            .filter_map(|event| {
                let reply = match event {
                    Event::PtyWrite(message) => message,
                    Event::ColorRequest(index, format)
                        if index < alacritty_terminal::term::color::COUNT =>
                    {
                        let color = indexed(index, self.term.colors(), self.palette);
                        format(Rgb {
                            r: (color >> 16) as u8,
                            g: (color >> 8) as u8,
                            b: color as u8,
                        })
                    }
                    _ => return None,
                };
                Some(reply.into_bytes())
            })
            .collect()
    }

    /// Positive deltas look back into history. Incoming bytes do not force the user to the bottom.
    pub fn scroll(&mut self, lines: i32) {
        self.term
            .scroll_display(Scroll::Delta(lines.clamp(-10_000, 10_000)));
    }

    pub fn bottom(&mut self) {
        self.term.scroll_display(Scroll::Bottom);
    }
    pub fn app_cursor(&self) -> bool {
        self.term.mode().contains(TermMode::APP_CURSOR)
    }
    pub fn bracketed_paste(&self) -> bool {
        self.term.mode().contains(TermMode::BRACKETED_PASTE)
    }
    pub fn alternate(&self) -> bool {
        self.term.mode().contains(TermMode::ALT_SCREEN)
    }

    /// Build just the visible rows. Fixed-width ASCII can be shaped as a single run.
    /// Isolate wide/combined glyphs so a fallback font cannot shift subsequent columns.
    pub fn screen(&self) -> Screen {
        let view = self.term.renderable_content();
        let rows = self.term.screen_lines();
        let cursor = point_to_viewport(view.display_offset, view.cursor.point)
            .filter(|p| view.cursor.shape != CursorShape::Hidden && p.line < rows)
            .map(|p| (p.column.0, p.line));
        let mut lines: Vec<Vec<Run>> = vec![Vec::new(); rows];
        let mut previous_ascii = false;
        for entry in view.display_iter {
            let Some(p) = point_to_viewport(view.display_offset, entry.point) else {
                continue;
            };
            let Some(row) = lines.get_mut(p.line) else {
                continue;
            };
            let cell = entry.cell;
            let flags = cell.flags;
            if flags.contains(Flags::WIDE_CHAR_SPACER) {
                continue;
            }
            let width = if flags.contains(Flags::WIDE_CHAR) {
                2
            } else {
                1
            };
            let mut fg = resolve(cell.fg, view.colors, self.palette);
            let mut bg = resolve(cell.bg, view.colors, self.palette);
            if flags.contains(Flags::DIM) {
                fg = dim(fg, self.palette);
            }
            if flags.contains(Flags::INVERSE) {
                std::mem::swap(&mut fg, &mut bg);
            }
            let bold = flags.contains(Flags::BOLD);
            // The grid already accounts for tab stops. Never expand tabs again in the text shaper.
            let masked = cell.c.is_control()
                || flags.intersects(Flags::HIDDEN | Flags::LEADING_WIDE_CHAR_SPACER);
            let ch = if masked { ' ' } else { cell.c };
            let combining = if masked {
                &[][..]
            } else {
                cell.zerowidth().unwrap_or_default()
            };
            let ascii = width == 1 && ch.is_ascii() && combining.is_empty();
            let col = p.column.0;
            if previous_ascii
                && ascii
                && let Some(last) = row.last_mut()
                && last.col + last.cells == col
                && (last.fg, last.bg, last.bold) == (fg, bg, bold)
            {
                last.cells += 1;
                last.text.push(ch);
            } else {
                let mut text = String::new();
                text.push(ch);
                text.extend(combining.iter().copied());
                if masked && width == 2 {
                    text.push(' ');
                }
                row.push(Run {
                    col,
                    cells: width,
                    text,
                    fg,
                    bg,
                    bold,
                });
            }
            previous_ascii = ascii;
        }
        // Trim only invisible trailing padding. Spaces with a background still paint cells.
        for line in &mut lines {
            while let Some(last) = line.last_mut() {
                if last.bg != self.palette.bg {
                    break;
                }
                let len = last.text.trim_end_matches(' ').len();
                last.cells -= last.text.len() - len;
                last.text.truncate(len);
                if len != 0 {
                    break;
                }
                line.pop();
            }
        }
        Screen { lines, cursor }
    }
}

fn rgb(color: Rgb) -> u32 {
    u32::from_be_bytes([0, color.r, color.g, color.b])
}

fn dim(color: u32, defaults: &Palette) -> u32 {
    let [_, r, g, b] = color.to_be_bytes();
    // Faint text should lose contrast on a light background too.
    let target = if defaults.bg == DAYLIGHT.bg { 255 } else { 0 };
    let fade = |v: u8| ((u16::from(v) * 2 + target) / 3) as u8;
    u32::from_be_bytes([0, fade(r), fade(g), fade(b)])
}

fn resolve(color: Color, palette: &Colors, defaults: &Palette) -> u32 {
    match color {
        Color::Spec(value) => rgb(value),
        Color::Named(named) => indexed(named as usize, palette, defaults),
        Color::Indexed(i) => indexed(usize::from(i), palette, defaults),
    }
}

fn indexed(i: usize, palette: &Colors, defaults: &Palette) -> u32 {
    if let Some(override_color) = palette[i] {
        return rgb(override_color);
    }
    match i {
        0..=15 => defaults.ansi[i],
        16..=231 => {
            let levels = [0, 95, 135, 175, 215, 255];
            let index = i - 16;
            u32::from_be_bytes([
                0,
                levels[index / 36],
                levels[(index / 6) % 6],
                levels[index % 6],
            ])
        }
        232..=255 => 0x010101 * (8 + 10 * (i as u32 - 232)),
        257 => defaults.bg,
        258 => defaults.cursor,
        259..=266 => dim(defaults.ansi[i - 259], defaults),
        267 => defaults.ansi[15],
        268 => dim(defaults.fg, defaults),
        _ => defaults.fg,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(screen: &Screen, y: usize) -> String {
        screen.lines[y].iter().map(|r| r.text.as_str()).collect()
    }

    #[test]
    fn split_utf8_and_combining_characters_preserve_columns() {
        let mut term = Terminal::new(20, 3);
        for b in "A中e\u{301}Z".bytes() {
            assert!(term.feed(&[b]).is_empty());
        }
        let s = term.screen();
        assert_eq!(line(&s, 0), "A中e\u{301}Z");
        assert_eq!(s.lines[0][1].cells, 2);
        assert_eq!(s.lines[0].last().unwrap().col, 4);
        assert_eq!(s.cursor, Some((5, 0)));
    }

    #[test]
    fn ansi_color_inverse_and_hidden_text() {
        let mut term = Terminal::new(30, 5);
        term.feed(b"\x1b[1;38;2;1;2;3;48;5;196mX\x1b[7mY\x1b[0;8msecret");
        let screen = term.screen();
        let x = &screen.lines[0][0];
        let y = &screen.lines[0][1];
        assert!(x.bold);
        assert_eq!((x.fg, x.bg), (0x010203, 0xff0000));
        assert_eq!((y.fg, y.bg), (0xff0000, 0x010203));
        assert_eq!(line(&screen, 0), "XY");
    }

    #[test]
    fn changing_theme_recolors_existing_cells_but_keeps_truecolor_and_cube() {
        let mut term = Terminal::new(24, 3);
        term.feed(b"A\x1b[31mB\x1b[38;5;12mC\x1b[38;2;1;2;3;48;5;196mD\x1b[0m");
        for (theme, palette) in [
            (Theme::Graphite, &GRAPHITE),
            (Theme::Daylight, &DAYLIGHT),
            (Theme::Tide, &TIDE),
        ] {
            term.set_theme(theme);
            let screen = term.screen();
            let row = &screen.lines[0];
            assert_eq!(line(&screen, 0), "ABCD");
            assert!(screen.lines[1].is_empty());
            assert_eq!(screen.cursor, Some((4, 0)));
            assert_eq!((row[0].fg, row[0].bg), (palette.fg, palette.bg));
            assert_eq!(row[1].fg, palette.ansi[1]);
            assert_eq!(row[2].fg, palette.ansi[12]);
            assert_eq!((row[3].fg, row[3].bg), (0x010203, 0xff0000));
        }
    }

    #[test]
    fn theme_queries_respect_osc_overrides_and_resets() {
        let mut term = Terminal::new(12, 3);
        term.feed(b"\x1b]4;1;rgb:12/34/56\x07\x1b[31mR");
        term.set_theme(Theme::Daylight);
        assert_eq!(term.screen().lines[0][0].fg, 0x123456);
        assert_eq!(
            term.feed(b"\x1b]4;1;?\x07\x1b]10;?;?;?\x07"),
            vec![
                b"\x1b]4;1;rgb:1212/3434/5656\x07".to_vec(),
                b"\x1b]10;rgb:2626/3333/4747\x07".to_vec(),
                b"\x1b]11;rgb:f8f8/fafa/fcfc\x07".to_vec(),
                b"\x1b]12;rgb:0808/7676/6d6d\x07".to_vec(),
            ]
        );
        term.feed(b"\x1b]104;1\x07");
        assert_eq!(term.screen().lines[0][0].fg, DAYLIGHT.ansi[1]);
    }

    #[test]
    fn switching_theme_preserves_scrollback_and_partial_escape_sequences() {
        let mut term = Terminal::new(12, 2);
        term.feed(b"first\r\nsecond\r\nthird\x1b[3");
        term.scroll(1);
        term.set_theme(Theme::Graphite);
        let scrolled = term.screen();
        assert_eq!(scrolled.cursor, None);
        assert_eq!(line(&scrolled, 0), "first");
        assert_eq!(scrolled.lines[0][0].fg, GRAPHITE.fg);
        term.bottom();
        term.feed(b"2m!");
        let screen = term.screen();
        assert_eq!(line(&screen, 1), "third!");
        assert_eq!(screen.lines[1][1].fg, GRAPHITE.ansi[2]);
    }

    #[test]
    fn alternate_screen_resize_and_modes() {
        let mut term = Terminal::new(12, 4);
        term.feed(b"shell\x1b[?1049h\x1b[Hvim\x1b[?25l\x1b[?1h\x1b[?2004h");
        assert!(term.alternate() && term.app_cursor() && term.bracketed_paste());
        assert_eq!(term.screen().cursor, None);
        assert_eq!(line(&term.screen(), 0), "vim");
        term.resize(30, 6);
        assert_eq!(term.screen().lines.len(), 6);
        term.feed(b"\x1b[?1049l\x1b[?25h\x1b[?1l\x1b[?2004l");
        assert!(!term.alternate() && !term.app_cursor() && !term.bracketed_paste());
        assert_eq!(line(&term.screen(), 0), "shell");
        assert_eq!(term.feed(b"\x1b[18t"), vec![b"\x1b[8;6;30t".to_vec()]);
    }

    #[test]
    fn history_and_replies_are_independent() {
        let mut term = Terminal::new(10, 2);
        term.feed(b"first\r\nsecond\r\nthird");
        term.scroll(1);
        assert_eq!(line(&term.screen(), 0), "first");
        assert_eq!(term.screen().cursor, None);
        term.bottom();
        assert_eq!(line(&term.screen(), 1), "third");
        assert_eq!(term.feed(b"\x1b[6n"), vec![b"\x1b[2;6R".to_vec()]);
    }

    #[test]
    fn tabs_use_grid_stops_not_font_layout() {
        let mut term = Terminal::new(20, 3);
        term.feed(b"a\tb");
        assert_eq!(line(&term.screen(), 0), "a       b");
        assert_eq!(term.screen().cursor, Some((9, 0)));
    }

    #[test]
    fn clipboard_queries_and_writes_are_ignored() {
        let mut term = Terminal::new(12, 2);
        assert!(term.feed(b"\x1b]52;c;?\x07\x1b]52;c;QQ==\x07").is_empty());
        assert!(term.flush_expired().1.is_empty());
        assert_eq!(term.screen().cursor, Some((0, 0)));
    }
}
