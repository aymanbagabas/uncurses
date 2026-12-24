//! Rendering checked against an independent terminal emulator.
//!
//! Each case paints frames, renders them, feeds the bytes to `vt100`, and
//! compares every cell the emulator shows with the painted frame: its text,
//! its width, its colors, and the attributes `vt100` tracks (bold, italic,
//! inverse, and underline).

use std::sync::Arc;

use super::{Canvas, Glyph, Pen, Placement};
use crate::ansi::c0::Bs;
use crate::ansi::cursor::{Cha, Cub, Cuf, Cup, Decrc, Decsc, Ri};
use crate::ansi::emit::{assert_sent, holds, seq};
use crate::ansi::hyperlink::CloseLink;
use crate::ansi::mode::{Mode, ResetMode, SetMode};
use crate::ansi::screen::{Dch, Dl, Ech, Ed, El, Ich, Il, Rep, ScrollRegion, Sd, Su};
use crate::ansi::sequence::spell;
use crate::color::{Color, Profile};
use crate::renderer::Optimizations;
use crate::renderer::Renderer;
use crate::style::sgr::RESET;
use crate::style::{Link, Style, StyleDiff, UnderlineStyle};

/// A canvas and the emulator its output feeds.
struct Harness {
    canvas: Canvas,
    renderer: Renderer,
    vt: vt100::Parser,
    out: Vec<u8>,
    profile: Profile,
    onlcr: bool,
}

impl Harness {
    fn new(width: u16, height: u16) -> Self {
        let canvas = Canvas::new(width, height);
        let mut renderer = Renderer::new();
        renderer.set_external_sync(true);
        Self {
            canvas,
            renderer,
            vt: vt100::Parser::new(height, width, 0),
            out: Vec::new(),
            profile: Profile::TrueColor,
            // The canvas assumes a cooked terminal unless told otherwise.
            onlcr: true,
        }
    }

    /// Render, feed the emulator, and return the bytes.
    fn render(&mut self) -> &[u8] {
        self.out.clear();
        self.renderer.render(&mut self.canvas, &mut self.out);
        self.feed();
        &self.out
    }

    /// Feed the bytes in `out` to the emulator, as the terminal sees them,
    /// checking each edit at the point the terminal reaches it.
    fn feed(&mut self) {
        self.strict_check();
    }

    /// Feed `out` an edit at a time, checking before each what every
    /// terminal needs: a `REP` never reaches the last column; no erase or
    /// character edit while the cursor waits to wrap; erases with no
    /// reverse or underline; character, line, and scroll edits with the
    /// default background and no reverse.
    fn strict_check(&mut self) {
        let (edits, tail) = split_edits(&self.out, self.onlcr);
        let w = self.canvas.width();
        if w == 0 {
            self.vt
                .process(&cooked(expand_repeats(&self.out), self.onlcr));
            return;
        }
        for Edit {
            before,
            final_byte,
            n,
        } in edits
        {
            self.vt.process(&before);
            let s = self.vt.screen();
            let (_, col) = s.cursor_position();
            let ctx = || {
                format!(
                    "final {:?} n {n} col {col} w {w} bytes {:?}",
                    final_byte as char,
                    String::from_utf8_lossy(&self.out)
                )
            };
            match final_byte {
                b'b' => {
                    assert!(col < w, "REP after a glyph in the last column: {}", ctx());
                    assert!(
                        usize::from(col) + n < usize::from(w),
                        "REP reaches the last column: {}",
                        ctx()
                    );
                }
                b'X' | b'K' | b'J' | b'@' | b'P' => {
                    assert!(col < w, "edit in pending wrap: {}", ctx());
                    assert!(
                        !s.inverse() && !s.underline(),
                        "edit with reverse or underline: {}",
                        ctx()
                    );
                    if matches!(final_byte, b'@' | b'P') {
                        assert!(
                            s.bgcolor() == vt100::Color::Default,
                            "ICH/DCH with a background: {}",
                            ctx()
                        );
                    }
                }
                b'L' | b'M' | b'S' | b'T' => {
                    assert!(
                        !s.inverse() && s.bgcolor() == vt100::Color::Default,
                        "line edit with bg/reverse: {}",
                        ctx()
                    );
                }
                _ => {}
            }
        }
        self.vt.process(&tail);
    }

    /// Assert the emulator shows the painted frame.
    #[track_caller]
    fn assert_shown(&self, context: &str) {
        let screen = self.vt.screen();
        for y in 0..self.canvas.height() {
            for x in 0..self.canvas.width() {
                let cell = screen.cell(y, x).unwrap();
                let Some((glyph, pen)) = self.canvas.get(x, y) else {
                    // Never painted on a shared screen: still what was there.
                    if cell.contents() != "#" {
                        panic!(
                            "unpainted cell changed at ({x}, {y}) {context}\n{}",
                            self.dump()
                        );
                    }
                    continue;
                };
                let fail =
                    |what: &str| panic!("{what} differs at ({x}, {y}) {context}\n{}", self.dump());
                // A glyph cut by the right edge shows as its blank.
                let mut owner = x;
                while owner > 0 && self.canvas.get(owner, y).unwrap().0.is_continuation() {
                    owner -= 1;
                }
                let (owner_glyph, owner_pen) = self.canvas.get(owner, y).unwrap();
                let clipped = owner + u16::from(owner_glyph.width()) > self.canvas.width();
                let (glyph, pen) = if clipped {
                    (Glyph::SPACE, owner_pen.on_blank())
                } else {
                    (glyph, pen)
                };
                if glyph.is_continuation() {
                    if !cell.is_wide_continuation() {
                        fail("continuation");
                    }
                    continue;
                }
                let text = self.canvas.text(glyph);
                let contents = cell.contents();
                let shown = match contents.as_str() {
                    "" => " ",
                    text => text,
                };
                let (style, _) = self.canvas.pen_style(pen);
                let style = crate::style::diff::convert_style(style, self.profile);
                let has = |flag| style.attrs.contains(flag);
                use crate::style::AttrFlags as A;
                // A blank shows only its background, or in reverse video
                // its foreground, and the lines drawn through it.
                let glyph_shows = shown != " " || has(A::REVERSE);
                let checks = [
                    ("text", shown == &*text),
                    ("width", cell.is_wide() == (glyph.width() == 2)),
                    ("fg", !glyph_shows || cell.fgcolor() == vt_color(style.fg)),
                    ("bg", cell.bgcolor() == vt_color(style.bg)),
                    ("bold", shown == " " || cell.bold() == has(A::BOLD)),
                    ("italic", shown == " " || cell.italic() == has(A::ITALIC)),
                    ("inverse", cell.inverse() == has(A::REVERSE)),
                    // `vt100` reads the colon form of a styled underline as
                    // no underline, so only the plain shapes compare.
                    (
                        "underline",
                        !matches!(
                            style.underline,
                            UnderlineStyle::None | UnderlineStyle::Single
                        ) || cell.underline() == (style.underline == UnderlineStyle::Single),
                    ),
                ];
                for (what, ok) in checks {
                    if !ok {
                        fail(what);
                    }
                }
            }
        }
    }

    fn dump(&self) -> String {
        format!(
            "canvas:\n{}\nterminal:\n{}\nbytes: {:?}",
            (0..self.canvas.height())
                .map(|y| (0..self.canvas.width())
                    .map(|x| match self.canvas.get(x, y) {
                        Some((glyph, _)) => self.canvas.text(glyph).to_string(),
                        None => "?".into(),
                    })
                    .collect::<String>())
                .collect::<Vec<_>>()
                .join("\n"),
            self.vt.screen().contents(),
            String::from_utf8_lossy(&self.out),
        )
    }
}

/// A sequence that edits or repeats, with the bytes before it as the
/// terminal sees them, repeats spelled out and line feeds cooked.
struct Edit {
    before: Vec<u8>,
    final_byte: u8,
    n: usize,
}

/// `bytes` with each line feed preceded by a carriage return, as a
/// terminal driver with ONLCR does, when `onlcr`.
fn cooked(bytes: Vec<u8>, onlcr: bool) -> Vec<u8> {
    if !onlcr {
        return bytes;
    }
    let mut cooked = Vec::with_capacity(bytes.len());
    for b in bytes {
        if b == b'\n' {
            cooked.push(b'\r');
        }
        cooked.push(b);
    }
    cooked
}

/// Split `bytes` before every CSI that edits or repeats, and the bytes
/// after the last of them.
fn split_edits(bytes: &[u8], onlcr: bool) -> (Vec<Edit>, Vec<u8>) {
    let cook = |piece: Vec<u8>| cooked(piece, onlcr);
    let mut pieces = Vec::new();
    // Bytes to feed before the next piece's own bytes: a REP's copies.
    let mut carry: Vec<u8> = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b && bytes.get(i + 1) == Some(&b'[') {
            let end = i
                + 2
                + bytes[i + 2..]
                    .iter()
                    .position(|b| (0x40..=0x7e).contains(b))
                    .unwrap();
            let f = bytes[end];
            if b"bXKJ@PLMST".contains(&f) {
                let n: usize = std::str::from_utf8(&bytes[i + 2..end])
                    .unwrap()
                    .parse()
                    .unwrap_or(1);
                let mut piece = std::mem::take(&mut carry);
                piece.extend(cook(expand_repeats(&bytes[start..i])));
                pieces.push(Edit {
                    before: piece,
                    final_byte: f,
                    n,
                });
                if f == b'b' {
                    let mut g = i - 1;
                    while (bytes[g] & 0xC0) == 0x80 {
                        g -= 1;
                    }
                    for _ in 0..n {
                        carry.extend_from_slice(&bytes[g..i]);
                    }
                    start = end + 1;
                } else {
                    start = i;
                }
                i = end + 1;
                continue;
            }
            i = end + 1;
        } else {
            i += 1;
        }
    }
    let mut tail = carry;
    tail.extend(cook(expand_repeats(&bytes[start..])));
    (pieces, tail)
}

/// `bytes` with every `REP` spelled out as copies of the glyph before it,
/// which a `REP` must follow directly.
fn expand_repeats(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    // Where the last glyph written starts in `out`, while it is the last
    // thing written.
    let mut last: Option<usize> = None;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            0x1b if bytes.get(i + 1) == Some(&b'[') => {
                let end = i
                    + 2
                    + bytes[i + 2..]
                        .iter()
                        .position(|b| (0x40..=0x7e).contains(b))
                        .unwrap();
                if bytes[end] == b'b' {
                    let n: usize = std::str::from_utf8(&bytes[i + 2..end])
                        .unwrap()
                        .parse()
                        .unwrap_or(1);
                    let start = last.expect("REP must follow a glyph");
                    let glyph = out[start..].to_vec();
                    for _ in 0..n {
                        out.extend_from_slice(&glyph);
                    }
                    // `vt100` would see the copies as the last glyph.
                    last = Some(out.len() - glyph.len());
                } else {
                    out.extend_from_slice(&bytes[i..=end]);
                    last = None;
                }
                i = end + 1;
            }
            0x1b if bytes.get(i + 1) != Some(&b']') => {
                // A two-byte escape, such as a reverse index.
                out.extend_from_slice(&bytes[i..i + 2]);
                last = None;
                i += 2;
            }
            0x1b => {
                // OSC 8 runs to `ESC \`.
                let end = i
                    + 2
                    + bytes[i + 2..]
                        .windows(2)
                        .position(|w| w == spell!(ST))
                        .unwrap()
                    + 2;
                out.extend_from_slice(&bytes[i..end]);
                last = None;
                i = end;
            }
            b if b < 0x20 || b == 0x7f => {
                out.push(b);
                last = None;
                i += 1;
            }
            b => {
                let len = match b {
                    0xf0.. => 4,
                    0xe0.. => 3,
                    0xc0.. => 2,
                    _ => 1,
                };
                last = Some(out.len());
                out.extend_from_slice(&bytes[i..i + len]);
                i += len;
            }
        }
    }
    out
}

fn vt_color(color: Option<Color>) -> vt100::Color {
    match color {
        None => vt100::Color::Default,
        Some(Color::Indexed(n)) => vt100::Color::Idx(n),
        Some(Color::Rgb(r, g, b)) => vt100::Color::Rgb(r, g, b),
        Some(named) => vt100::Color::Idx(named.named_index().unwrap()),
    }
}

fn next(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    x
}

/// Text with every shape a column can take: ASCII, wide CJK, narrow
/// non-ASCII, combining clusters, and controls that are dropped.
const PIECES: &[&str] = &[
    "a",
    "hello",
    "  ",
    "x y z",
    "\u{4e2d}\u{6587}",
    "\u{d55c}",
    "\u{e9}t\u{e9}",
    "e\u{301}",
    "\u{3b1}\u{3b2}",
    "|",
    "\t",
    "\n",
    "status bar",
    "\u{2500}\u{2500}\u{2500}",
    "\u{30ab}\u{30bf}\u{30ab}\u{30ca}",
];

fn pens(canvas: &mut Canvas) -> Vec<Pen> {
    let link = Arc::new(Link {
        url: "https://example.test".into(),
        params: "id=1".into(),
    });
    let styles = [
        Style::new(),
        Style::new().bold(),
        Style::new().fg(Color::Red),
        Style::new().fg(Color::BrightCyan).bg(Color::Blue),
        Style::new().bg(Color::Indexed(200)),
        Style::new()
            .fg(Color::Rgb(1, 2, 3))
            .bg(Color::Rgb(250, 128, 0))
            .italic(),
        Style::new().reverse(),
        Style::new().faint().underline(),
        Style::new()
            .underline_style(UnderlineStyle::Curly)
            .underline_color(Color::Red),
        Style::new().bg(Color::Green),
    ];
    let mut pens: Vec<Pen> = styles.iter().map(|s| canvas.pen(s)).collect();
    pens.push(canvas.linked_pen(&Style::new().fg(Color::Blue), &link));
    pens
}

fn paint_randomly(canvas: &mut Canvas, pens: &[Pen], state: &mut u64) {
    let (w, h) = (canvas.width(), canvas.height());
    for _ in 0..(next(state) % 12) {
        let x = (next(state) % u64::from(w)) as u16;
        let y = (next(state) % u64::from(h)) as u16;
        let pen = pens[(next(state) % pens.len() as u64) as usize];
        match next(state) % 13 {
            0 => canvas.clear(),
            10 => shift_rows(canvas, &mut *state),
            11 | 12 => shift_row_sideways(canvas, y, &mut *state),
            1 => {
                let len = (next(state) % u64::from(w)) as u16;
                let glyph = [
                    Glyph::SPACE,
                    Glyph::ascii(b'#').unwrap(),
                    Glyph::scalar('\u{4e2d}', 2).unwrap(),
                ][(next(state) % 3) as usize];
                canvas.fill(x, y, len, glyph, pen);
            }
            2 => {
                canvas.put(x, y, Glyph::scalar('\u{ff21}', 2).unwrap(), pen);
            }
            _ => {
                let mut text = String::new();
                for _ in 0..=(next(state) % 4) {
                    text.push_str(PIECES[(next(state) % PIECES.len() as u64) as usize]);
                }
                canvas.put_str(x, y, &text, pen);
            }
        }
    }
}

/// Move a random block of rows up or down, as a scrolling view does.
fn shift_rows(canvas: &mut Canvas, state: &mut u64) {
    let h = canvas.height();
    if h < 2 {
        return;
    }
    let distance = 1 + (next(state) % u64::from(h - 1)) as u16;
    let rows: Vec<(Vec<Glyph>, Vec<Pen>)> = (0..h)
        .map(|y| {
            let (g, p) = canvas.row_mut(y).unwrap();
            (g.to_vec(), p.to_vec())
        })
        .collect();
    let up = next(state).is_multiple_of(2);
    for y in 0..h - distance {
        let (to, from) = if up {
            (y, y + distance)
        } else {
            (y + distance, y)
        };
        let (g, p) = canvas.row_mut(to).unwrap();
        g.copy_from_slice(&rows[usize::from(from)].0);
        p.copy_from_slice(&rows[usize::from(from)].1);
    }
}

/// Insert or delete cells in row `y`, as typing into a line does, keeping
/// wide glyphs whole.
fn shift_row_sideways(canvas: &mut Canvas, y: u16, state: &mut u64) {
    let w = usize::from(canvas.width());
    let (glyphs, pens) = canvas.row_mut(y).unwrap();
    let at = (next(state) % w as u64) as usize;
    let n = 1 + (next(state) % 6) as usize;
    if at + n >= w || glyphs[at].is_continuation() {
        return;
    }
    if next(state).is_multiple_of(2) {
        glyphs.copy_within(at..w - n, at + n);
        pens.copy_within(at..w - n, at + n);
        glyphs[at..at + n].fill(Glyph::ascii(b'+').unwrap());
    } else {
        glyphs.copy_within(at + n..w, at);
        pens.copy_within(at + n..w, at);
        glyphs[w - n..].fill(Glyph::SPACE);
        pens[w - n..].fill(Pen::DEFAULT);
    }
    // Wide glyphs cut at either edge of the move become blanks.
    let mut x = 0;
    while x < w {
        let width = usize::from(glyphs[x].width());
        let whole = width > 0
            && x + width <= w
            && glyphs[x + 1..x + width].iter().all(|g| g.is_continuation());
        if !whole {
            glyphs[x] = Glyph::SPACE;
            pens[x] = pens[x].on_blank();
        }
        x += if whole { width } else { 1 };
    }
}

/// A log view: numbered lines above a status bar.
fn log_frame(canvas: &mut Canvas, first_line: usize, status: Pen) {
    let h = canvas.height();
    canvas.clear();
    for y in 0..h - 1 {
        let n = first_line + usize::from(y);
        let line = format!("{n:>4} | request served in {} ms", n * 7 % 97);
        canvas.put_str(0, y, &line, Pen::DEFAULT);
    }
    canvas.put_str(0, h - 1, &format!(" status: line {first_line} "), status);
}

#[test]
fn a_log_that_grows_by_a_line_scrolls_its_region() {
    // Line edits and a scroll region both move the lines, and the cursor's
    // place decides which is shorter: a delete at the top and an insert
    // above the status bar going up, the region coming back. Either opens
    // a default blank row, so the status bar's reverse pen is reset first.
    const LOG: ScrollRegion = ScrollRegion {
        top: 0,
        bottom: Some(10),
    };
    for (optimizations, up, down) in [
        (
            Optimizations::default(),
            seq![
                RESET,
                Cup::new(0, 0),
                Dl::new(1),
                Cup::new(10, 0),
                Il::new(1)
            ],
            seq![RESET, LOG, Sd::new(1), ScrollRegion::SCREEN],
        ),
        (
            Optimizations::default().difference(Optimizations::IL_DL),
            seq![RESET, LOG, Su::new(1), ScrollRegion::SCREEN],
            seq![RESET, LOG, Sd::new(1), ScrollRegion::SCREEN],
        ),
    ] {
        let mut h = Harness::new(60, 12);
        h.renderer
            .set_optimizations(optimizations | Optimizations::ONLCR);
        let status = h.canvas.pen(&Style::new().reverse());
        log_frame(&mut h.canvas, 0, status);
        h.render();
        log_frame(&mut h.canvas, 1, status);
        let bytes = h.render().to_vec();
        h.assert_shown("scrolled log");
        // The moved lines are scrolled, not repainted, and the status bar
        // is left alone.
        let text = String::from_utf8_lossy(&bytes);
        assert!(bytes.starts_with(&up), "{text:?}");
        assert!(bytes.len() < 90, "{} bytes: {text:?}", bytes.len());

        // Moving back down scrolls the other way.
        log_frame(&mut h.canvas, 0, status);
        let bytes = h.render().to_vec();
        h.assert_shown("scrolled back");
        let text = String::from_utf8_lossy(&bytes);
        assert!(bytes.starts_with(&down), "{text:?}");
    }
}

#[test]
fn repeated_rows_still_find_their_distance() {
    // Rows that repeat vote for many distances; the block's own distance
    // still collects the most votes.
    let mut h = Harness::new(20, 10);
    let line = "x".repeat(20);
    for y in 0..10 {
        h.canvas
            .put_str(0, y, if y % 2 == 0 { "====" } else { &line }, Pen::DEFAULT);
    }
    h.render();
    shift_rows(&mut h.canvas, &mut 7);
    h.render();
    h.assert_shown("repeated rows");
}

/// The whole screen scrolls a row by a line feed on its last row, or a
/// reverse index on its first, where the row it opens is drawn next.
#[test]
fn the_whole_screen_scrolls_from_its_edges() {
    const WORDS: [&str; 23] = [
        "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel", "india",
        "juliett", "kilo", "lima", "mike", "november", "oscar", "papa", "quebec", "romeo",
        "sierra", "tango", "uniform", "victor", "whiskey",
    ];
    let mut h = Harness::new(20, 12);
    let paint = |h: &mut Harness, shift: usize| {
        for y in 0..12 {
            let n = usize::from(y) + shift;
            let row = format!("{} {}", WORDS[n % 23], WORDS[n * 7 % 23]);
            h.canvas.fill(0, y, 20, Glyph::SPACE, Pen::DEFAULT);
            h.canvas.put_str(0, y, &row, Pen::DEFAULT);
        }
        h.render().to_vec()
    };
    paint(&mut h, 10);
    assert_eq!(paint(&mut h, 11), b"\r\nwhiskey quebec");
    h.assert_shown("up");
    assert_sent!(paint(&mut h, 10), Cup::new(0, 0), Ri, "kilo bravo");
    h.assert_shown("down");
}

#[test]
fn repeating_rows_scroll_by_the_shortest_distance() {
    // Rows that repeat every three match at distances 1, 4, -2, and more;
    // the block that moved by one is the longest, and it wins.
    let mut h = Harness::new(30, 15);
    let rows = ["aaaa aaaa", "bbbb bbbb", "cccc cccc"];
    for y in 0..15 {
        h.canvas
            .put_str(0, y, rows[usize::from(y) % 3], Pen::DEFAULT);
    }
    h.render();
    for y in 0..15 {
        h.canvas.fill(0, y, 30, Glyph::SPACE, Pen::DEFAULT);
        h.canvas
            .put_str(0, y, rows[(usize::from(y) + 1) % 3], Pen::DEFAULT);
    }
    let bytes = h.render().to_vec();
    h.assert_shown("repeating rows");
    let text = String::from_utf8_lossy(&bytes);
    // A line feed on the last row moves every row up by one.
    assert!(text.starts_with("\r\n"), "{text:?}");
}

#[test]
fn short_moves_use_backspace_and_line_feed_where_they_keep_their_meaning() {
    let mut h = Harness::new(20, 4);
    h.renderer
        .set_optimizations(Optimizations::xterm() | Optimizations::BS);
    h.onlcr = false;
    h.canvas.put_str(0, 0, "abcdef", Pen::DEFAULT);
    h.render();
    let mut caret = Vec::new();
    h.renderer.place_cursor(&h.canvas, &mut caret, 4, 0);
    h.vt.process(&caret);
    h.canvas.put_str(2, 0, "X", Pen::DEFAULT);
    // Two backspaces, not `CSI 2 D`.
    assert_eq!(h.render(), b"\x08\x08X");
    h.canvas.put_str(3, 1, "Y", Pen::DEFAULT);
    // Without ONLCR a line feed keeps the column.
    assert_eq!(h.render(), b"\nY");
    h.assert_shown("short moves");
}

#[test]
fn the_pen_carries_over_between_renders() {
    let mut h = Harness::new(20, 2);
    let red = h.canvas.pen(&Style::new().fg(Color::Red));
    h.canvas.put_str(0, 0, "a", red);
    assert_sent!(
        h.render(),
        RESET,
        Cup::new(0, 0),
        Ed::Below,
        Style::new().fg(Color::Red),
        "a"
    );
    h.canvas.put_str(1, 0, "b", red);
    assert_eq!(h.render(), b"b");
    h.assert_shown("carried pen");
    // Handing the terminal back resets the pen once.
    h.out.clear();
    h.renderer.reset_pen(&mut h.out);
    assert_sent!(h.out, RESET);
    h.out.clear();
    h.renderer.reset_pen(&mut h.out);
    assert!(h.out.is_empty());
    h.canvas.put_str(2, 0, "c", red);
    assert_sent!(h.render(), Style::new().fg(Color::Red), "c");
    // A pen someone else set is not trusted, nor a link they may have
    // opened.
    h.vt.process(&seq![Style::new().bold().underline()]);
    h.renderer.forget_pen();
    h.canvas.put_str(3, 0, "d", red);
    let again = StyleDiff {
        from: Style::new().bold(),
        to: Style::new().fg(Color::Red),
    };
    assert_sent!(h.render(), again, CloseLink, "d");
    h.assert_shown("after someone else's pen");
}

#[test]
fn pens_a_profile_draws_alike_need_no_change() {
    let mut h = Harness::new(20, 2);
    h.profile = Profile::Ansi256;
    h.renderer.set_color_profile(h.profile);
    // Both reduce to the same palette entry.
    let a = h.canvas.pen(&Style::new().fg(Color::Rgb(255, 0, 0)));
    let b = h.canvas.pen(&Style::new().fg(Color::Rgb(254, 1, 1)));
    h.canvas.put_str(0, 0, "a", a);
    h.canvas.put_str(1, 0, "b", b);
    assert_sent!(
        h.render(),
        RESET,
        Cup::new(0, 0),
        Ed::Below,
        Style::new().fg(Color::Indexed(196)),
        "ab"
    );
    h.assert_shown("reduced pens");
}

#[test]
fn clusters_are_kept_whole_around_the_single_scalar_path() {
    let mut canvas = Canvas::new(20, 1);
    let end = canvas.put_str(
        0,
        0,
        "e\u{301}\u{e9}\u{301}\u{65e5}\u{672c}\u{1f1fa}\u{1f1f8}x",
        Pen::DEFAULT,
    );
    let texts: Vec<String> = (0..end)
        .filter_map(|x| canvas.get(x, 0))
        .filter(|(g, _)| !g.is_continuation())
        .map(|(g, _)| canvas.text(g).to_string())
        .collect();
    assert_eq!(
        texts,
        [
            "e\u{301}",
            "\u{e9}\u{301}",
            "\u{65e5}",
            "\u{672c}",
            "\u{1f1fa}\u{1f1f8}",
            "x"
        ]
    );
}

#[test]
fn random_frames_render_to_what_is_painted() {
    for (width, height) in [(1, 1), (2, 3), (13, 5), (40, 12), (80, 3)] {
        let mut state = 0x2545_f491_4f6c_dd1d ^ u64::from(width) << 32 ^ u64::from(height);
        let mut h = Harness::new(width, height);
        let pens = pens(&mut h.canvas);
        for frame in 0..300 {
            paint_randomly(&mut h.canvas, &pens, &mut state);
            h.render();
            h.assert_shown(&format!("{width}x{height} frame {frame}"));
            // Nothing changed, so nothing is written.
            h.out.clear();
            h.renderer.render(&mut h.canvas, &mut h.out);
            assert!(
                h.out.is_empty(),
                "idle render wrote {:?}",
                String::from_utf8_lossy(&h.out)
            );
        }
    }
}

#[test]
fn repainting_the_same_frame_writes_nothing() {
    let mut h = Harness::new(20, 4);
    let pen = h.canvas.pen(&Style::new().fg(Color::Green));
    h.canvas.put_str(0, 1, "same \u{4e2d} text", pen);
    h.render();
    h.canvas.clear();
    h.canvas.put_str(0, 1, "same \u{4e2d} text", pen);
    assert!(h.render().is_empty());
}

#[test]
fn a_single_change_writes_a_move_and_the_glyph() {
    let mut h = Harness::new(80, 24);
    h.canvas.put_str(0, 0, "hello", Pen::DEFAULT);
    h.render();
    h.canvas.put_str(40, 12, "x", Pen::DEFAULT);
    assert_sent!(h.render(), Cup::new(12, 40), "x");
    h.assert_shown("single change");
}

/// Clusters the terminal draws at their measured width join one write.
#[test]
fn a_row_of_clusters_is_one_write() {
    let mut h = Harness::new(40, 2);
    h.render();
    let text = "e\u{301}a\u{308}".repeat(5);
    h.canvas.put_str(0, 0, &text, Pen::DEFAULT);
    assert_eq!(h.render(), text.as_bytes());
    h.assert_shown("clusters");
}

#[test]
fn a_blank_tail_is_erased_instead_of_written() {
    let mut h = Harness::new(80, 2);
    let blue = h.canvas.pen(&Style::new().bg(Color::Blue));
    h.canvas.put_str(0, 0, &"x".repeat(80), Pen::DEFAULT);
    h.render();
    h.canvas.fill(10, 0, 70, Glyph::SPACE, blue);
    // The cursor waits past the last column, and naming the column ends
    // the wait.
    assert_sent!(h.render(), Cha(10), Style::new().bg(Color::Blue), El::Right);
    h.assert_shown("blank tail");
}

#[test]
fn a_cleared_frame_is_one_erase() {
    let mut h = Harness::new(80, 24);
    for y in 0..24 {
        h.canvas
            .put_str(0, y, "content that fills part of every row", Pen::DEFAULT);
    }
    h.render();
    h.canvas.clear();
    assert_sent!(h.render(), Cup::new(0, 0), Ed::Below);
    h.assert_shown("cleared");
}

#[test]
fn rows_that_went_blank_at_the_bottom_are_one_erase() {
    let mut h = Harness::new(40, 10);
    for y in 0..10 {
        h.canvas.put_str(0, y, "some text", Pen::DEFAULT);
    }
    h.render();
    for y in 4..10 {
        h.canvas.fill(0, y, 40, Glyph::SPACE, Pen::DEFAULT);
    }
    assert_sent!(h.render(), Cup::new(4, 0), Ed::Below);
    h.assert_shown("bottom blank");
}

#[test]
fn a_long_blank_run_inside_a_row_is_erased_in_place() {
    let mut h = Harness::new(60, 2);
    let row: String = ('a'..='z').cycle().take(60).collect();
    h.canvas.put_str(0, 0, &row, Pen::DEFAULT);
    h.render();
    h.canvas.fill(10, 0, 30, Glyph::SPACE, Pen::DEFAULT);
    // From past the full row, naming the column ends the wait.
    assert_sent!(h.render(), Cha(10), Ech::new(30));
    h.assert_shown("interior blanks");
}

#[test]
fn a_full_row_wraps_into_the_next_without_a_move() {
    let mut h = Harness::new(4, 2);
    h.render();
    h.canvas.put_str(0, 0, "abcd", Pen::DEFAULT);
    h.canvas.put_str(0, 1, "efgh", Pen::DEFAULT);
    assert_eq!(h.render(), b"abcdefgh");
    h.assert_shown("wrap splice");
}

#[test]
fn painting_over_half_a_wide_glyph_blanks_the_other_half() {
    let mut h = Harness::new(6, 1);
    h.canvas.put_str(0, 0, "\u{4e2d}\u{6587}", Pen::DEFAULT);
    h.render();
    h.canvas.put_str(1, 0, "x", Pen::DEFAULT);
    h.render();
    h.assert_shown("left half");
    h.canvas.put_str(2, 0, "y", Pen::DEFAULT);
    h.render();
    h.assert_shown("right half");
    assert_eq!(
        h.canvas.text(h.canvas.get(0, 0).unwrap().0).to_string(),
        " "
    );
}

#[test]
fn the_cursor_is_placed_from_where_rendering_left_it() {
    let mut h = Harness::new(80, 24);
    h.canvas.put_str(0, 3, "prompt>", Pen::DEFAULT);
    h.render();
    // The cursor waits after the text, so the caret is already there.
    h.out.clear();
    h.renderer.place_cursor(&h.canvas, &mut h.out, 7, 3);
    assert!(h.out.is_empty());
    h.renderer.place_cursor(&h.canvas, &mut h.out, 10, 3);
    // Three known blanks cost less than a four-byte cursor instruction.
    assert_eq!(h.out, b"   ");
    h.vt.process(&h.out);
    assert_eq!(h.vt.screen().cursor_position(), (3, 10));
    // After someone else moves it, the next move is absolute.
    h.renderer.invalidate_tracked_cursor();
    h.out.clear();
    h.renderer.place_cursor(&h.canvas, &mut h.out, 11, 3);
    assert_sent!(h.out, Cup::new(3, 11));
}

#[test]
fn an_assumed_blank_screen_redraws_only_what_is_not_blank() {
    let mut h = Harness::new(20, 3);
    h.canvas.put_str(2, 1, "kept", Pen::DEFAULT);
    h.render();
    h.vt.process(&seq![Ed::All]);
    h.renderer.assume_blank();
    // The pen is taken back, and a link closed: the erase came from
    // someone else.
    assert_sent!(h.render(), Cup::new(1, 2), RESET, CloseLink, "kept");
    h.assert_shown("after clear");
}

#[test]
fn painting_nothing_leaves_a_wide_glyph_whole() {
    let mut canvas = Canvas::new(6, 1);
    canvas.put_str(0, 0, "\u{4e2d}", Pen::DEFAULT);
    let wide = canvas.get(0, 0).unwrap().0;
    canvas.put_str(1, 0, "", Pen::DEFAULT);
    canvas.put_str(1, 0, "\n\t", Pen::DEFAULT);
    canvas.fill(1, 0, 0, Glyph::SPACE, Pen::DEFAULT);
    assert_eq!(canvas.get(0, 0).unwrap().0, wide);
    assert!(canvas.get(1, 0).unwrap().0.is_continuation());
}

fn link(url: &str) -> Arc<Link> {
    Arc::new(Link {
        url: url.into(),
        params: String::new(),
    })
}

/// Tables keep every entry they hand out, so a kept pen or glyph means the
/// same thing however many others were made and however many frames pass.
#[test]
fn kept_pens_and_glyphs_stay_valid_across_renders() {
    let mut h = Harness::new(4, 1);
    let kept = h
        .canvas
        .linked_pen(&Style::new(), &link("https://kept.example"));
    let cluster = h.canvas.glyph("o\u{308}\u{301}").unwrap();
    for i in 0..3000 {
        let pen = h
            .canvas
            .linked_pen(&Style::new(), &link(&format!("https://{i}.example")));
        h.canvas
            .glyph(&format!("{}\u{301}", char::from_u32(0x4e00 + i).unwrap()));
        h.canvas.put_str(0, 0, "x", pen);
        h.render();
    }
    assert_eq!(
        h.canvas.pen_style(kept).1.unwrap().url,
        "https://kept.example"
    );
    assert_eq!(&*h.canvas.text(cluster), "o\u{308}\u{301}");
}

/// Compacting keeps what the frames and the terminal use, and a pen made
/// before it, or by another canvas, draws with the default look rather than
/// another entry's link.
#[test]
fn compacting_keeps_live_pens_and_retires_the_rest() {
    let mut h = Harness::new(4, 1);
    let stale = h
        .canvas
        .linked_pen(&Style::new(), &link("https://bank.example"));
    let live = h.canvas.linked_pen(
        &Style::new().underline_color(Color::Red),
        &link("https://live.example"),
    );
    h.canvas.put_str(0, 0, "x", live);
    h.render();
    h.canvas.compact();
    let (_, url) = h.canvas.pen_style(stale);
    assert!(url.is_none(), "a retired pen resolved to {url:?}");
    // The terminal still draws with the live pen; changing it closes the link.
    let red = h.canvas.pen(&Style::new().fg(Color::Red));
    h.canvas.put_str(0, 0, "y", red);
    let bytes = String::from_utf8_lossy(h.render()).into_owned();
    assert!(bytes.contains(&CloseLink.to_string()), "{bytes:?}");
    h.assert_shown("after compacting");

    let other = Canvas::new(1, 1).linked_pen(&Style::new(), &link("https://other.example"));
    assert!(h.canvas.pen_style(other).1.is_none());
}

/// Controls never reach the terminal through a glyph or a link: a terminal
/// would act on them.
#[test]
fn controls_are_refused_in_glyphs_and_links() {
    let mut canvas = Canvas::new(10, 1);
    assert_eq!(canvas.glyph_of_width("a\x1b]52;c;cHduZWQ=\x07", 1), None);
    assert_eq!(canvas.glyph("e\u{9b}"), None);
    assert_eq!(Glyph::scalar('\u{85}', 1), None);
    let pen = canvas.linked_pen(
        &Style::new(),
        &link("https://x.example/\x1b\\\x1b]0;owned\x07"),
    );
    assert_eq!(pen, Pen::DEFAULT);
}

/// A profile change repaints what the old profile drew.
#[test]
fn a_profile_change_repaints_shown_cells() {
    let mut h = Harness::new(4, 1);
    let pen = h.canvas.pen(&Style::new().fg(Color::Rgb(250, 10, 10)));
    h.canvas.put_str(0, 0, "abcd", pen);
    h.render();
    h.profile = Profile::Ansi256;
    h.renderer.set_color_profile(h.profile);
    assert!(String::from_utf8_lossy(h.render()).contains("38;5;"));
    h.assert_shown("reduced");
}

/// Rows that repeat every four, moved up one: the shortest distance gets
/// the votes, and one row is repainted.
#[test]
fn periodic_rows_scroll_by_one() {
    let mut h = Harness::new(40, 80);
    let pens: Vec<Pen> = (0..4u8)
        .map(|k| h.canvas.pen(&Style::new().fg(Color::Rgb(40 * k, 200, 100))))
        .collect();
    let row = "x".repeat(40);
    let paint = |canvas: &mut Canvas, shift: usize| {
        for y in 0..80 {
            canvas.put_str(0, y, &row, pens[(usize::from(y) + shift) % 4]);
        }
    };
    paint(&mut h.canvas, 0);
    h.render();
    paint(&mut h.canvas, 1);
    let bytes = h.render().to_vec();
    h.assert_shown("periodic");
    assert!(
        bytes.starts_with(b"\r\n"),
        "{:?}",
        String::from_utf8_lossy(&bytes)
    );
    assert!(bytes.len() < 100, "{} bytes", bytes.len());
}

/// A canvas that does not own the screen draws only what it paints and
/// never erases or scrolls rows it has not drawn in full.
#[test]
fn a_shared_screen_keeps_what_the_canvas_did_not_draw() {
    let mut h = Harness::new(20, 6);
    h.renderer.set_placement(Placement::Shared);
    h.canvas.unpaint();
    h.vt.process(b"history 0\r\nhistory 1\r\nhistory 2");
    for frame in 0..4 {
        for y in 3..6 {
            h.canvas.fill(0, y, 20, Glyph::SPACE, Pen::DEFAULT);
            h.canvas.put_str(
                0,
                y,
                if frame % 2 == 0 {
                    "short"
                } else {
                    "a longer line"
                },
                Pen::DEFAULT,
            );
        }
        h.render();
        let rows: Vec<String> = h.vt.screen().rows(0, 20).collect();
        assert_eq!(&rows[..3], ["history 0", "history 1", "history 2"]);
        assert_eq!(
            rows[3].trim_end(),
            if frame % 2 == 0 {
                "short"
            } else {
                "a longer line"
            }
        );
    }
    // Unpainted, the canvas draws nothing, so it writes nothing.
    h.canvas.unpaint();
    h.renderer.invalidate();
    assert_eq!(h.render(), b"");
    let rows: Vec<String> = h.vt.screen().rows(0, 20).collect();
    assert_eq!(&rows[..3], ["history 0", "history 1", "history 2"]);
}

#[test]
fn malformed_rows_and_empty_sizes_render_without_panicking() {
    let mut h = Harness::new(6, 2);
    let wide = Glyph::scalar('\u{4e2d}', 2).unwrap();
    let (glyphs, _) = h.canvas.row_mut(0).unwrap();
    glyphs[0] = Glyph::CONTINUATION;
    glyphs[5] = wide;
    let (glyphs, _) = h.canvas.row_mut(1).unwrap();
    glyphs[1] = wide;
    glyphs[2] = wide;
    h.render();
    h.canvas.put_str(0, 0, "abcdef", Pen::DEFAULT);
    h.render();
    h.canvas.resize(0, 0);
    h.renderer.invalidate();
    h.render();
    h.canvas.resize(5, 2);
    h.renderer.invalidate();
    h.canvas.put_str(0, 1, "x", Pen::DEFAULT);
    h.render();
}

/// Whoever erased the screen reset the pen first, so a kept pen is set
/// again rather than trusted.
#[test]
fn a_kept_pen_is_set_again_after_an_outside_erase() {
    let mut h = Harness::new(10, 2);
    let red = h.canvas.pen(&Style::new().fg(Color::Red));
    h.canvas.put_str(0, 0, "ab", red);
    h.render();
    h.vt.process(&seq![RESET, Ed::All]);
    h.renderer.assume_blank();
    h.render();
    h.assert_shown("after an outside erase");
}

/// A cluster glyph kept from before a compaction never names another
/// cluster; it draws a replacement in the columns it claims.
#[test]
fn a_kept_cluster_glyph_never_names_another_after_compacting() {
    let mut canvas = Canvas::new(4, 1);
    let mut renderer = Renderer::new();
    let kept = canvas.glyph("e\u{301}").unwrap();
    let live = canvas.glyph("o\u{308}").unwrap();
    canvas.put(0, 0, live, Pen::DEFAULT);
    renderer.render(&mut canvas, &mut Vec::new());
    canvas.compact();
    assert_eq!(&*canvas.text(kept), "\u{fffd}");
    assert_eq!(&*canvas.text(canvas.get(0, 0).unwrap().0), "o\u{308}");
    assert_eq!(
        canvas
            .glyph("e\u{301}")
            .map(|g| canvas.text(g).to_string())
            .as_deref(),
        Some("e\u{301}")
    );
}

#[test]
fn a_cluster_that_does_not_fit_leaves_blanks() {
    let mut canvas = Canvas::new(3, 1);
    assert_eq!(canvas.put_str(0, 0, "ab\u{4e2d}", Pen::DEFAULT), 3);
    assert_eq!(canvas.get(2, 0).unwrap().0, Glyph::SPACE);
}

#[test]
fn controls_take_no_columns() {
    let mut canvas = Canvas::new(10, 1);
    assert_eq!(canvas.put_str(0, 0, "a\tb\nc\x1b", Pen::DEFAULT), 3);
}

#[test]
fn resizing_keeps_what_fits_and_repaints() {
    let mut h = Harness::new(10, 3);
    h.canvas.put_str(0, 0, "0123456789", Pen::DEFAULT);
    h.canvas.put_str(7, 1, "\u{4e2d}", Pen::DEFAULT);
    h.render();
    h.canvas.resize(8, 2);
    h.renderer.invalidate();
    h.vt.set_size(2, 8);
    h.render();
    h.assert_shown("resized");
    // The wide glyph the new edge cuts stays, clipped, to come back whole.
    assert_eq!(h.canvas.get(7, 1).unwrap().0.width(), 2);
}

/// Pens reduced to a palette follow the canvas as it grows, and as an
/// inline band releases rows, whose colors leave with them.
#[test]
fn reduced_pens_follow_the_canvas_through_resizes_and_released_rows() {
    let mut h = Harness::new(1, 1);
    h.profile = Profile::Ansi256;
    h.renderer.set_color_profile(Profile::Ansi256);
    let red = h.canvas.pen(&Style::new().fg(Color::Rgb(200, 40, 40)));
    h.canvas.put_str(0, 0, "a", red);
    h.render();
    for (width, height) in [(1, 2), (3, 2)] {
        h.canvas.resize(width, height);
        h.vt.set_size(height, width);
        h.canvas.put_str(0, height - 1, "bcd", red);
        h.render();
        h.assert_shown(&format!("grown to {width}x{height}"));
    }
    // A band of a red row over a blue one gives up the red row; a sparse
    // change to the blue row leaves the rest of it blue.
    let mut h = Harness::new(8, 2);
    h.profile = Profile::Ansi256;
    h.renderer.set_color_profile(Profile::Ansi256);
    h.renderer.set_placement(Placement::Inline);
    h.renderer
        .set_optimizations(Optimizations::xterm() | Optimizations::BCE);
    let on = |h: &mut Harness, (r, g, b)| h.canvas.pen(&Style::new().bg(Color::Rgb(r, g, b)));
    let (red, blue) = (on(&mut h, (200, 30, 30)), on(&mut h, (30, 30, 200)));
    h.canvas.put_str(0, 0, "        ", red);
    h.canvas.put_str(0, 1, "        ", blue);
    h.render();
    h.canvas.drop_rows(1);
    h.renderer.release_rows(1);
    h.canvas.put_str(0, 0, "     ", red);
    h.out.clear();
    h.renderer.render(&mut h.canvas, &mut h.out);
    let blue = h.canvas.get(7, 0).unwrap().1.reduced(Profile::Ansi256);
    assert_eq!(
        h.renderer.projection.pens.get(7).copied().unwrap_or(blue),
        blue
    );
    assert!(
        !holds(&h.out, &seq![El::Right]),
        "{:?}",
        h.out.escape_ascii().to_string()
    );
}

/// A band that gives up rows without keeping an image, and one that waits
/// to wrap when its width goes to zero, render without panicking.
#[test]
fn a_band_shrinks_to_nothing_without_an_image() {
    let mut h = Harness::new(8, 3);
    h.renderer.set_placement(Placement::Inline);
    h.renderer.set_history(crate::renderer::History::Damage);
    for y in 0..3 {
        h.canvas.put_str(0, y, "abcdefgh", Pen::DEFAULT);
    }
    h.render();
    h.canvas.resize(8, 2);
    h.render();
    h.canvas.resize(0, 2);
    h.render();
    h.canvas.resize(4, 1);
    h.canvas.put_str(0, 0, "wxyz", Pen::DEFAULT);
    h.render();
}

/// Without autowrap the last column holds the cursor: it waits for no
/// wrap.
#[test]
fn without_autowrap_the_last_column_holds_the_cursor() {
    let mut h = Harness::new(10, 2);
    h.vt.process(&seq![ResetMode(Mode::AUTO_WRAP)]);
    h.renderer.set_autowrap(false);
    h.canvas.put_str(0, 0, "abcdefghij", Pen::DEFAULT);
    h.render();
    assert_eq!(
        h.renderer.tracked_cursor(),
        Some(crate::layout::Position::new(9, 0))
    );
    h.canvas.put_str(0, 1, "k", Pen::DEFAULT);
    h.render();
    h.assert_shown("after the last column");
}

/// A synchronized frame that scrolls rows it then repairs keeps its
/// markers however short; inside an update the caller brackets, a frame
/// brackets nothing.
#[test]
fn a_frame_that_repairs_a_scroll_stays_synchronized() {
    let rows = |h: &mut Harness, start: usize| {
        for y in 0..4u16 {
            let side = char::from(b'A' + y as u8);
            let line: String = (0..10)
                .map(|x| char::from(b'a' + ((x * 3 + (usize::from(y) + start) * 7) % 26) as u8))
                .collect();
            h.canvas
                .put_str(0, y, &format!("{side}|{line}"), Pen::DEFAULT);
        }
    };
    let mut h = Harness::new(12, 4);
    h.renderer.set_external_sync(false);
    h.renderer.set_synchronized_output(true);
    rows(&mut h, 0);
    h.render();
    rows(&mut h, 1);
    let out = h.render().to_vec();
    let text = out.escape_ascii().to_string();
    // The rows scrolled with a line feed at the foot, and the side column
    // they carried is drawn again.
    assert!(out.len() < 128 && text.contains("A\\r\\nB"), "{text}");
    assert!(
        out.starts_with(&seq![SetMode(Mode::SYNCHRONIZED_OUTPUT)]),
        "{text}"
    );
    h.assert_shown("after a repaired scroll");
    h.renderer.set_external_sync(true);
    rows(&mut h, 2);
    let out = h.render().to_vec();
    assert!(
        !holds(&out, b"2026"),
        "{:?}",
        out.escape_ascii().to_string()
    );
}

/// Forgetting cells another writer drew over draws them again, though the
/// canvas did not change.
#[test]
fn forgotten_cells_are_drawn_again_from_the_image() {
    let mut h = Harness::new(10, 2);
    h.canvas.put_str(0, 0, "hello", Pen::DEFAULT);
    h.render();
    h.vt.process(&seq![Cup::new(0, 1), "X"]);
    h.renderer.forget_cells(1, 0, 1);
    h.render();
    h.assert_shown("forgotten cell");
    assert_eq!(h.render(), b"");
}

/// Rows a screen gains show what the terminal had there, which the
/// renderer never erased: blanks painted there are drawn.
#[test]
fn rows_a_shared_screen_gains_are_drawn() {
    let mut h = Harness::new(4, 2);
    h.renderer.set_placement(Placement::Shared);
    h.vt.process(&seq![Cup::new(1, 0), "####"]);
    h.canvas.resize(4, 1);
    h.canvas.put_str(0, 0, "ab", Pen::DEFAULT);
    h.render();
    h.canvas.resize(4, 2);
    h.canvas.put_str(0, 1, "    ", Pen::DEFAULT);
    h.render();
    assert_eq!(h.vt.screen().contents_between(1, 0, 1, 4).trim_end(), "");
}

/// Compacting a canvas this renderer did not draw last leaves what it
/// knows of the one it did.
#[test]
fn compacting_another_canvas_keeps_the_drawn_one_exact() {
    let mut h = Harness::new(8, 1);
    h.canvas.put_str(0, 0, "e\u{301}", Pen::DEFAULT);
    h.render();
    let mut other = Canvas::new(8, 1);
    other.put_str(0, 0, "o\u{308}a\u{301}", Pen::DEFAULT);
    h.renderer.compact(&mut other);
    h.canvas.put_str(2, 0, "u\u{308}", Pen::DEFAULT);
    h.render();
    h.assert_shown("after compacting another canvas");
}

#[test]
#[ignore = "long fuzz; run with --ignored"]
fn fuzz_random_frames_with_resizes() {
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    for round in 0..400 {
        let (mut width, mut height) = (
            1 + (next(&mut state) % 90) as u16,
            1 + (next(&mut state) % 30) as u16,
        );
        let mut h = Harness::new(width, height);
        // Each round draws on a different terminal.
        let mut optimizations = Optimizations::xterm();
        for flag in [
            Optimizations::BS,
            Optimizations::ONLCR,
            Optimizations::ECH,
            Optimizations::BCE,
            Optimizations::CHA,
            Optimizations::VPA,
            Optimizations::CSR,
            Optimizations::IL_DL,
            Optimizations::ICH,
            Optimizations::DCH,
            Optimizations::REP,
            Optimizations::TABS,
        ] {
            optimizations.set(flag, next(&mut state).is_multiple_of(2));
        }
        h.onlcr = optimizations.contains(Optimizations::ONLCR);
        h.profile =
            [Profile::TrueColor, Profile::Ansi256, Profile::Ansi][(next(&mut state) % 3) as usize];
        h.renderer.set_optimizations(optimizations);
        h.renderer.set_color_profile(h.profile);
        let hand_back = next(&mut state).is_multiple_of(2);
        let pens = pens(&mut h.canvas);
        for frame in 0..200 {
            if next(&mut state).is_multiple_of(50) {
                width = 1 + (next(&mut state) % 90) as u16;
                height = 1 + (next(&mut state) % 30) as u16;
                h.canvas.resize(width, height);
                h.renderer.invalidate();
                h.vt.set_size(height, width);
            }
            if next(&mut state).is_multiple_of(97) {
                h.renderer.invalidate();
            }
            paint_randomly(&mut h.canvas, &pens, &mut state);
            h.render();
            if hand_back && next(&mut state).is_multiple_of(3) {
                // The terminal goes back to the application between frames.
                h.out.clear();
                h.renderer.reset_pen(&mut h.out);
                h.feed();
                if next(&mut state).is_multiple_of(2) {
                    h.vt.process(&seq![Style::new().bold().reverse().bg(Color::Red)]);
                    h.renderer.forget_pen();
                }
            }
            h.assert_shown(&format!(
                "round {round} {width}x{height} frame {frame} {optimizations:?} {:?}",
                h.profile
            ));
        }
    }
}

#[test]
#[ignore = "long fuzz; run with --ignored"]
fn fuzz_painting_over_a_shared_screen() {
    let mut state = 0x6a09_e667_f3bc_c908u64;
    for round in 0..400 {
        let (width, height) = (
            1 + (next(&mut state) % 90) as u16,
            1 + (next(&mut state) % 30) as u16,
        );
        let mut h = Harness::new(width, height);
        h.renderer.set_placement(Placement::Shared);
        h.canvas.unpaint();
        let fill: Vec<u8> = (0..height)
            .flat_map(|y| seq![Cup::new(y, 0), "#".repeat(width.into()).as_str()])
            .collect();
        h.vt.process(&fill);
        h.renderer
            .set_optimizations(Optimizations::modern() | Optimizations::BS);
        h.onlcr = false;
        let pens = pens(&mut h.canvas);
        for frame in 0..100 {
            if next(&mut state).is_multiple_of(37) {
                // Someone else resets the pen and erases the screen.
                h.vt.process(&seq![RESET, Ed::All]);
                h.renderer.assume_blank();
            }
            for _ in 0..(next(&mut state) % 6) {
                let x = (next(&mut state) % u64::from(width)) as u16;
                let y = (next(&mut state) % u64::from(height)) as u16;
                let pen = pens[(next(&mut state) % pens.len() as u64) as usize];
                let len = (next(&mut state) % u64::from(width)) as u16;
                match next(&mut state) % 3 {
                    0 => {
                        h.canvas.fill(x, y, len, Glyph::SPACE, pen);
                    }
                    1 => {
                        h.canvas
                            .put(x, y, Glyph::scalar('\u{4e2d}', 2).unwrap(), pen);
                    }
                    _ => {
                        let text = PIECES[(next(&mut state) % PIECES.len() as u64) as usize];
                        h.canvas.put_str(x, y, text, pen);
                    }
                }
            }
            h.render();
            h.assert_shown(&format!(
                "shared round {round} {width}x{height} frame {frame}"
            ));
        }
    }
}

/// Only the cells that changed count against an erase: a status line whose
/// text got one cell shorter prints that blank rather than erasing the
/// blanks that were already there.
#[test]
fn an_erase_pays_only_against_what_changed() {
    let mut h = Harness::new(160, 2);
    let bar = h.canvas.pen(&Style::new().bg(Color::Rgb(24, 32, 48)));
    h.canvas
        .put_str(1, 0, "INSERT  04  Ghostty 1.4 + Kitty 0.51 ", bar);
    h.render();
    h.canvas.clear();
    h.canvas
        .put_str(1, 0, "NORMAL  19  19,200 cells/frame      ", bar);
    let reading = "NORMAL  19  19,200 cells/frame      ";
    assert_sent!(h.render(), Cha(1), reading, RESET, " ");
    h.assert_shown("status");
}

/// A run of text stops where the blanks that end the row begin, so they
/// are erased rather than printed with it.
#[test]
fn a_run_stops_for_the_blanks_that_end_the_row() {
    let mut h = Harness::new(80, 2);
    h.canvas.put_str(0, 0, &"x".repeat(40), Pen::DEFAULT);
    h.render();
    h.canvas.clear();
    h.canvas.put_str(0, 0, "hello", Pen::DEFAULT);
    assert_sent!(h.render(), "\rhello", El::Right);
    h.assert_shown("tail");
    // A blank unchanged where the tail starts goes with the rest, erased
    // from where the run leaves the cursor rather than stepped past.
    h.canvas.put_str(0, 0, "abcdefgh ijk", Pen::DEFAULT);
    h.render();
    h.canvas.clear();
    h.canvas.put_str(0, 0, "ABCDEFGH", Pen::DEFAULT);
    assert_sent!(h.render(), "\rABCDEFGH", El::Right);
    h.assert_shown("tail from the cursor");
}

/// Changed blanks inside a row are erased when that beats printing them,
/// and printed as a blank and a repeat when that beats the erase and the
/// move past it.
#[test]
fn blanks_inside_a_row_take_the_cheapest_form() {
    for (optimizations, expected) in [
        (
            Optimizations::xterm(),
            seq!["\rab", Ech::new(20), Cuf::new(20), "cd"],
        ),
        (Optimizations::modern(), seq!["\rab ", Rep::new(19), "cd"]),
    ] {
        let mut h = Harness::new(80, 2);
        h.renderer
            .set_optimizations(optimizations | Optimizations::ONLCR);
        h.canvas.put_str(0, 0, &"x".repeat(80), Pen::DEFAULT);
        h.render();
        h.canvas
            .put_str(0, 0, &format!("ab{}cd", " ".repeat(20)), Pen::DEFAULT);
        assert_eq!(h.render(), expected, "{optimizations:?}");
        h.assert_shown("inner blanks");
    }
}

/// With default tab stops, a move forward takes tabs, and one tab past the
/// column and a backspace when that is shorter.
#[test]
fn tabs_move_forward_to_the_stops() {
    let mut h = Harness::new(160, 2);
    h.renderer.set_optimizations(
        Optimizations::xterm() | Optimizations::TABS | Optimizations::BS | Optimizations::ONLCR,
    );
    h.canvas.put_str(0, 0, &"x".repeat(160), Pen::DEFAULT);
    h.render();
    for x in [7, 32, 39, 55, 158] {
        h.canvas.put_str(x, 0, "y", Pen::DEFAULT);
    }
    assert_sent!(
        h.render(),
        "\r\t",
        Bs,
        "y\t\t\ty\t",
        Bs,
        "y\t\t",
        Bs,
        "y",
        Cuf::new(102),
        "y"
    );
    h.assert_shown("tabs");
}

/// The frame keeps looks: a color change the profile cannot show changes
/// nothing on the terminal, so nothing is written.
#[test]
fn a_change_the_profile_cannot_show_writes_nothing() {
    let mut h = Harness::new(20, 2);
    h.profile = Profile::Ansi256;
    h.renderer.set_color_profile(Profile::Ansi256);
    let a = h.canvas.pen(&Style::new().fg(Color::Rgb(250, 0, 0)));
    let b = h.canvas.pen(&Style::new().fg(Color::Rgb(252, 0, 0)));
    h.canvas.put_str(0, 0, "warm", a);
    h.render();
    h.canvas.put_str(0, 0, "warm", b);
    assert_eq!(h.render(), b"");
    assert_eq!(h.canvas.get(0, 0).map(|(_, pen)| pen), Some(b));
    assert_eq!(h.renderer.term.shown.pens[0], a.reduced(Profile::Ansi256));
    h.assert_shown("same look");
}

/// Pens written through `row_mut` take their looks before they are
/// compared.
#[test]
fn lent_rows_are_reduced_before_rendering() {
    let mut h = Harness::new(20, 2);
    h.profile = Profile::Ansi256;
    h.renderer.set_color_profile(Profile::Ansi256);
    let pen = h.canvas.pen(&Style::new().bg(Color::Rgb(0, 0, 250)));
    h.canvas.put_str(0, 0, "abc", pen);
    h.render();
    let other = h.canvas.pen(&Style::new().bg(Color::Rgb(0, 0, 252)));
    let (glyphs, pens) = h.canvas.row_mut(0).unwrap();
    for (x, b) in "abc".bytes().enumerate() {
        glyphs[x] = Glyph::ascii(b).unwrap();
        pens[x] = other;
    }
    assert_eq!(h.render(), b"");
    h.assert_shown("lent row");
}

// ---------------------------------------------------------------------------
// Cases from an adversarial review.

/// The hyperlink open at each printable byte of `bytes`, from an OSC 8
/// state carried in `open`.
fn links_at_text(bytes: &[u8], open: &mut Option<String>) -> Vec<(u8, Option<String>)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(spell!(OSC 8 ;)) {
            let end = i + bytes[i..].windows(2).position(|w| w == spell!(ST)).unwrap();
            let body = String::from_utf8_lossy(&bytes[i + 4..end]).into_owned();
            let url = body
                .split_once(';')
                .map(|(_, u)| u.to_string())
                .unwrap_or_default();
            *open = (!url.is_empty()).then_some(url);
            i = end + 2;
        } else if bytes[i] == 0x1b {
            let end = i
                + 2
                + bytes[i + 2..]
                    .iter()
                    .position(|b| (0x40..=0x7e).contains(b))
                    .unwrap();
            i = end + 1;
        } else {
            if bytes[i] >= 0x20 {
                out.push((bytes[i], open.clone()));
            }
            i += 1;
        }
    }
    out
}

#[test]
fn a_resize_keeps_the_link_open_until_closed() {
    let mut canvas = Canvas::new(10, 2);
    let mut renderer = Renderer::new();
    let linked = canvas.linked_pen(&Style::new(), &link("https://a.example"));
    canvas.put_str(0, 0, "L", linked);
    let mut out = Vec::new();
    renderer.render(&mut canvas, &mut out);
    let mut open = None;
    links_at_text(&out, &mut open);
    assert_eq!(open.as_deref(), Some("https://a.example"));
    // The terminal grew; the application repaints plain text.
    canvas.resize(12, 2);
    renderer.invalidate();
    canvas.put_str(0, 0, "plain", Pen::DEFAULT);
    out.clear();
    renderer.render(&mut canvas, &mut out);
    let texts = links_at_text(&out, &mut open);
    let plain: Vec<_> = texts.iter().filter(|(b, _)| *b == b'p').collect();
    assert!(
        plain.iter().all(|(_, link)| link.is_none()),
        "plain text drawn inside a link: {:?} bytes {:?}",
        plain,
        String::from_utf8_lossy(&out)
    );
}

fn stretch_pens(canvas: &mut Canvas) -> Vec<Pen> {
    let mut p = pens(canvas);
    for style in [
        Style::new().bg(Color::Blue),
        Style::new().bg(Color::Rgb(10, 200, 30)),
        Style::new().fg(Color::Green).bg(Color::Blue),
        Style::new().strikethrough(),
        Style::new().underline().bg(Color::Red),
        Style::new().reverse().fg(Color::Yellow),
        Style::new().fg(Color::Indexed(33)),
        Style::new().fg(Color::Rgb(200, 0, 0)),
        Style::new().fg(Color::Rgb(201, 0, 0)),
    ] {
        p.push(canvas.pen(&style));
    }
    p.push(canvas.linked_pen(
        &Style::new().underline().underline_color(Color::Blue),
        &link("https://b.example"),
    ));
    p
}

/// Paint shapes the new code paths care about.
fn paint_stretches(canvas: &mut Canvas, pens: &[Pen], state: &mut u64, shared: bool) {
    let (w, h) = (canvas.width(), canvas.height());
    if w == 0 || h == 0 {
        return;
    }
    let y = (next(state) % u64::from(h)) as u16;
    let x = (next(state) % u64::from(w)) as u16;
    let pen = |state: &mut u64| pens[(next(state) % pens.len() as u64) as usize];
    match next(state) % 9 {
        0 => {
            // A styled stretch: a pen change at every cell.
            let len = 1 + next(state) % u64::from(w);
            for k in 0..len as u16 {
                let c = b"ab#-"[(next(state) % 4) as usize];
                let p = pen(state);
                if x + k < w {
                    canvas.put(x + k, y, Glyph::ascii(c).unwrap(), p);
                }
            }
        }
        1 => {
            // A long blank stretch of one look inside text.
            let len = (next(state) % 80) as u16;
            canvas.fill(x, y, len, Glyph::SPACE, pen(state));
        }
        2 => {
            // Text, blanks, text, straddling the 64-cell windows.
            let lead = (next(state) % 70) as usize;
            let gap = 3 + (next(state) % 8) as usize;
            let s = format!("{}{}{}", "x".repeat(lead), " ".repeat(gap), "yz");
            canvas.put_str(0, y, &s, pen(state));
        }
        3 => {
            // Narrow non-ASCII with alternating pens, and a wide glyph.
            for k in 0..(next(state) % 8) as u16 {
                let g = [
                    canvas.glyph("\u{2500}").unwrap(),
                    canvas.glyph("\u{e9}").unwrap(),
                    canvas.glyph("\u{4e2d}").unwrap(),
                    canvas.glyph("e\u{301}").unwrap(),
                ][(next(state) % 4) as usize];
                let p = pen(state);
                canvas.put(x + k * 2 % w.max(1), y, g, p);
            }
        }
        4 if !shared => shift_row_sideways(canvas, y, state),
        5 if !shared => shift_rows(canvas, state),
        4 | 5 => {
            canvas.put(x, y, Glyph::scalar('\u{ff21}', 2).unwrap(), pen(state));
        }
        6 => {
            if next(state).is_multiple_of(4) {
                canvas.compact();
            }
        }
        _ if !shared => paint_randomly(canvas, pens, state),
        _ => {
            let text = PIECES[(next(state) % PIECES.len() as u64) as usize];
            canvas.put_str(x, y, text, pen(state));
        }
    }
}

#[test]
#[ignore = "long fuzz; run with --ignored"]
fn fuzz_profiles_shared_screens_and_stretches() {
    let seed: u64 = 1;
    let rounds: u64 = 300;
    let mut state = 0x9e37_79b9_7f4a_7c15u64 ^ seed.wrapping_mul(0x1234_5678_9abc_def1);
    for round in 0..rounds {
        let (width, height) = if next(&mut state).is_multiple_of(3) {
            (
                1 + (next(&mut state) % 5) as u16,
                1 + (next(&mut state) % 5) as u16,
            )
        } else {
            (
                1 + (next(&mut state) % 140) as u16,
                1 + (next(&mut state) % 20) as u16,
            )
        };
        let mut h = Harness::new(width, height);
        let mut optimizations = Optimizations::xterm();
        for flag in [
            Optimizations::BS,
            Optimizations::ONLCR,
            Optimizations::ECH,
            Optimizations::BCE,
            Optimizations::CHA,
            Optimizations::VPA,
            Optimizations::CSR,
            Optimizations::SU_SD,
            Optimizations::IL_DL,
            Optimizations::ICH,
            Optimizations::DCH,
            Optimizations::REP,
        ] {
            optimizations.set(flag, !next(&mut state).is_multiple_of(3));
        }
        h.onlcr = optimizations.contains(Optimizations::ONLCR);
        h.profile = [
            Profile::TrueColor,
            Profile::Ansi256,
            Profile::Ansi,
            Profile::Ascii,
            Profile::Disabled,
        ][(next(&mut state) % 5) as usize];
        h.renderer.set_optimizations(optimizations);
        h.renderer.set_color_profile(h.profile);
        let shared = next(&mut state).is_multiple_of(4);
        if shared {
            h.renderer.set_placement(Placement::Shared);
            h.canvas.unpaint();
            let fill: Vec<u8> = (0..height)
                .flat_map(|y| seq![Cup::new(y, 0), "#".repeat(width.into()).as_str()])
                .collect();
            h.vt.process(&fill);
        }
        let pens = stretch_pens(&mut h.canvas);
        for frame in 0..150 {
            for _ in 0..(1 + next(&mut state) % 4) {
                paint_stretches(&mut h.canvas, &pens, &mut state, shared);
            }
            h.render();
            if next(&mut state).is_multiple_of(5) {
                h.out.clear();
                h.renderer.reset_pen(&mut h.out);
                h.feed();
            }
            if next(&mut state).is_multiple_of(7) {
                // A caret somewhere.
                h.out.clear();
                let (x, y) = (
                    (next(&mut state) % u64::from(width)) as u16,
                    (next(&mut state) % u64::from(height)) as u16,
                );
                h.renderer.place_cursor(&h.canvas, &mut h.out, x, y);
                h.feed();
            }
            h.assert_shown(&format!(
                "seed {seed} round {round} {width}x{height} frame {frame} {optimizations:?} {:?} shared {shared}",
                h.profile
            ));
            // After a render the model shows every painted cell.
            let (c, term) = (&h.canvas, &h.renderer.term);
            for i in 0..c.planes.glyphs.len() {
                if c.planes.glyphs[i] != Glyph::UNKNOWN {
                    assert!(
                        c.planes.glyphs[i] == term.shown.glyphs[i]
                            && c.planes.pens[i].reduced(h.profile) == term.shown.pens[i],
                        "model left cell {i} unequal: next {:?}/{:?} shown {:?}/{:?} seed {seed} round {round} frame {frame} {width}x{height}",
                        c.planes.glyphs[i],
                        c.planes.pens[i],
                        term.shown.glyphs[i],
                        term.shown.pens[i]
                    );
                }
            }
        }
    }
}

#[test]
#[should_panic(expected = "REP reaches the last column")]
fn the_strict_check_catches_a_repeat_to_the_edge() {
    let mut h = Harness::new(6, 1);
    h.out = seq![Cup::new(0, 0), "ab", Rep::new(4)];
    h.strict_check();
}

#[test]
fn line_edits_scroll_without_su_sd() {
    // A VT102: scroll regions and line edits, but no SU/SD.
    let mut h = Harness::new(20, 30);
    h.renderer
        .set_optimizations(Optimizations::vt100() | Optimizations::ONLCR);
    for y in 0..30 {
        h.canvas
            .put_str(0, y, &format!("row {y:02} content"), Pen::DEFAULT);
    }
    h.render();
    // Rows 7..=20 move up by two into 5..=18; 19 and 20 are new.
    for y in 5..=18u16 {
        h.canvas
            .put_str(0, y, &format!("row {:02} content", y + 2), Pen::DEFAULT);
    }
    h.canvas.put_str(0, 19, "new a              ", Pen::DEFAULT);
    h.canvas.put_str(0, 20, "new b              ", Pen::DEFAULT);
    let bytes = h.render().to_vec();
    h.assert_shown("vt100 preset scroll");
    let text = String::from_utf8_lossy(&bytes);
    assert!(
        !['S', 'T'].iter().any(|scroll| text.contains(*scroll)),
        "SU/SD written to a terminal without them: {text:?}"
    );
}

#[test]
fn reset_pen_after_a_resize_closes_the_link() {
    let mut canvas = Canvas::new(10, 2);
    let mut renderer = Renderer::new();
    let linked = canvas.linked_pen(&Style::new(), &link("https://a.example"));
    canvas.put_str(0, 0, "L", linked);
    let mut out = Vec::new();
    renderer.render(&mut canvas, &mut out);
    // The window changes size, then the application hands the terminal back.
    canvas.resize(12, 2);
    renderer.invalidate();
    renderer.reset_pen(&mut out);
    let mut open = None;
    links_at_text(&out, &mut open);
    assert_eq!(
        open,
        None,
        "link still open after reset_pen: {:?}",
        String::from_utf8_lossy(&out)
    );
}

#[test]
fn cursor_addresses_cost_what_they_write() {
    use crate::ansi::cursor::Cup;
    use crate::ansi::emit::to_vec;
    for col in [0u16, 1, 5, 9, 10, 99] {
        for row in [0u16, 1, 9] {
            let cup = Cup::new(row, col);
            assert_eq!(
                cup.encoded_len(),
                to_vec(&cup).len(),
                "{row} {col} {:?}",
                String::from_utf8_lossy(&to_vec(&cup))
            );
        }
    }
}

/// Unpainted cells stay unpainted when the canvas grows beside them and
/// when they are only borrowed for editing.
#[test]
fn unpainted_cells_stay_unpainted_through_growth_and_borrowing() {
    use crate::buffer::SurfaceMut;
    let mut canvas = Canvas::new(1, 1);
    canvas.unpaint();
    canvas.resize(2, 1);
    canvas.put_str(1, 0, "X", Pen::DEFAULT);
    assert_eq!(canvas.get(0, 0), None);
    drop(canvas.cell_mut((0, 0).into()).unwrap());
    assert_eq!(canvas.get(0, 0), None);
}

/// A cell given more columns than its text draws keeps them as blanks after
/// it, so what follows lands where the layout put it.
#[test]
fn a_cell_wider_than_its_text_keeps_blanks_after_it() {
    use crate::buffer::SurfaceMut;
    use crate::cell::Cell;
    let mut canvas = Canvas::new(4, 1);
    canvas.set_cell((0, 0).into(), &Cell::new("X", 2));
    canvas.set_cell((2, 0).into(), &Cell::new("Y", 1));
    let text = |x| canvas.get(x, 0).map(|(g, _)| canvas.text(g).to_string());
    assert_eq!(
        [text(0), text(1), text(2)],
        [Some("X".into()), Some(" ".into()), Some("Y".into())]
    );
}

#[test]
fn a_shared_canvas_repaints_after_a_resize() {
    let mut canvas = Canvas::new(10, 2);
    let mut renderer = Renderer::new();
    renderer.set_placement(Placement::Shared);
    canvas.unpaint();
    canvas.put_str(0, 0, "abc", Pen::DEFAULT);
    let mut out = Vec::new();
    renderer.render(&mut canvas, &mut out);
    canvas.resize(12, 2);
    renderer.invalidate();
    out.clear();
    renderer.render(&mut canvas, &mut out);
    assert!(
        String::from_utf8_lossy(&out).contains("abc"),
        "nothing repainted: {:?}",
        String::from_utf8_lossy(&out)
    );
}

/// Typing into a line shifts the rest of it with `ICH` and draws only what
/// was typed; deleting shifts it back with `DCH`.
#[test]
fn typing_into_a_line_shifts_the_rest() {
    let mut h = Harness::new(40, 2);
    h.canvas.put_str(0, 0, "hello world", Pen::DEFAULT);
    h.render();
    h.canvas.put_str(0, 0, "hello big world", Pen::DEFAULT);
    assert_sent!(h.render(), Cub::new(5), Ich::new(4), "big");
    h.assert_shown("inserted");
    h.canvas.put_str(0, 0, "hello world    ", Pen::DEFAULT);
    assert_sent!(h.render(), Cub::new(3), Dch::new(4));
    h.assert_shown("deleted");
}

/// A shift is found from the first cell that is not a blank, past a cell
/// that matches by chance, and never where it would only rewrite the row.
#[test]
fn shifts_are_found_past_blanks_and_chance_matches() {
    for (before, after, expected) in [
        // The first changed cell is a blank in the frame each shift reads;
        // the cursor returns and prints "ab" again, cheaper than a move.
        (
            "ab cdefghijklmnop",
            "abX cdefghijklmnop",
            seq!["\rab", Ich::new(1), "X"],
        ),
        (
            "abX cdefghijklmnop",
            "ab cdefghijklmnop ",
            seq!["\rab", Dch::new(1)],
        ),
        // "word" takes "lowered_" before it; its "o" matches one by chance.
        (
            "  *counts.entry(word).or_insert(0) += 1;",
            "  *counts.entry(lowered_word).or_insert(0) += 1;",
            seq![Cub::new(24), Ich::new(8), "lowered_"],
        ),
        // A shift that lines up two cells of a row written again anyway.
        (
            "it writes moved and a",
            "next that draws draws of rows of only writes blank keeps rows drew elit",
            seq!["\rnext that draws draws of rows of only writes blank keeps rows drew elit"],
        ),
    ] {
        let mut h = Harness::new(80, 2);
        h.canvas.put_str(0, 0, before, Pen::DEFAULT);
        h.render();
        h.canvas.fill(0, 0, 80, Glyph::SPACE, Pen::DEFAULT);
        h.canvas.put_str(0, 0, after, Pen::DEFAULT);
        let bytes = h.render().to_vec();
        assert_eq!(
            bytes,
            expected,
            "{after:?}: {:?}",
            String::from_utf8_lossy(&bytes)
        );
        h.assert_shown(after);
    }
}

/// A run of one glyph is written once and repeated, short of the last
/// column, where one terminal would wrap at once.
#[test]
fn a_run_of_one_glyph_is_repeated() {
    let mut h = Harness::new(40, 2);
    h.renderer
        .set_optimizations(Optimizations::modern() | Optimizations::ONLCR);
    h.canvas.put_str(0, 0, &"=".repeat(30), Pen::DEFAULT);
    assert!(h.render().ends_with(&seq!["=", Rep::new(29)]));
    h.assert_shown("ascii");
    h.canvas.put_str(0, 1, &"─".repeat(40), Pen::DEFAULT);
    assert!(h.render().ends_with(&seq!["─", Rep::new(38), "─"]));
    h.assert_shown("box drawing");
}

#[test]
fn a_repeat_can_cross_an_unchanged_ascii_byte() {
    let mut h = Harness::new(20, 1);
    h.renderer
        .set_optimizations(Optimizations::modern() | Optimizations::ONLCR);
    h.canvas.put_str(3, 0, "=", Pen::DEFAULT);
    h.render();
    h.canvas.put_str(0, 0, "=======", Pen::DEFAULT);
    // Neither changed half would pay for REP alone.
    assert_sent!(h.render(), "\r=", Rep::new(6));
    h.assert_shown("repeat across an unchanged cell");
}

#[test]
fn a_box_edge_repeats_between_its_corners() {
    let mut h = Harness::new(10, 1);
    h.renderer.set_optimizations(Optimizations::modern());
    h.render();
    h.canvas.put_str(0, 0, "┌────────┐", Pen::DEFAULT);
    assert_sent!(h.render(), "┌─", Rep::new(7), "┐");
    h.assert_shown("interior REP");
}

#[test]
fn sparse_colors_change_once_per_column_and_finish_in_row_order() {
    let mut h = Harness::new(20, 3);
    h.onlcr = false;
    h.renderer
        .set_optimizations(Optimizations::xterm() | Optimizations::TABS | Optimizations::BS);
    let red = h.canvas.pen(&Style::new().fg(Color::Red));
    let green = h.canvas.pen(&Style::new().fg(Color::Green));
    h.render();
    for y in 0..3 {
        h.canvas.put_str(0, y, "a", red);
        h.canvas.put_str(8, y, "b", green);
    }
    // Six literals, ten SGR bytes, and eleven bytes of motion. Several
    // orders within a column have this cost.
    assert_eq!(h.render().len(), 27);
    h.assert_shown("two columns");
    // The next glyph needs neither a move nor a pen change.
    h.canvas.put_str(9, 2, "c", green);
    assert_eq!(h.render(), b"c");
    h.assert_shown("after the route");
}

#[test]
fn a_move_can_finish_by_printing_on_either_side_of_the_pen_change() {
    let mut h = Harness::new(40, 1);
    let red = h.canvas.pen(&Style::new().fg(Color::Red));
    let blue = h.canvas.pen(&Style::new().fg(Color::Blue));
    h.canvas.put_str(1, 0, "ab", red);
    h.canvas.put_str(4, 0, "cd", red);
    h.render();
    h.canvas.put_str(0, 0, "X", red);
    h.canvas.put_str(3, 0, "Y", blue);
    h.canvas.put_str(6, 0, "Z", red);
    assert_sent!(
        h.render(),
        "\rXab",
        Style::new().fg(Color::Blue),
        "Y",
        Style::new().fg(Color::Red),
        "cdZ"
    );
    h.assert_shown("reprinted gaps");
}

#[test]
fn recurring_routes_follow_the_current_paint_and_line_discipline() {
    let mut h = Harness::new(40, 8);
    let raw = Optimizations::BS | Optimizations::TABS | Optimizations::CHA;
    let red = h.canvas.pen(&Style::new().fg(Color::Red));
    let blue = h.canvas.pen(&Style::new().fg(Color::Blue));
    for (frame, text) in ["a", "b", "│", "d", "e", "f"].into_iter().enumerate() {
        h.onlcr = frame >= 4;
        h.renderer
            .set_optimizations(if h.onlcr { Optimizations::ONLCR } else { raw });
        for y in 0..8 {
            for x in [8, 24] {
                let pen = if frame % 2 == 0 { red } else { blue };
                h.canvas.put_str(x, y, text, pen);
            }
        }
        h.render();
        h.assert_shown("sparse columns");
        assert_eq!(h.vt.screen().cursor_position(), (7, 25));
        if h.onlcr {
            assert!(!h.out.iter().any(|b| matches!(b, 8 | 9)));
        } else {
            assert!(h.out.windows(2).any(|bytes| bytes == b"\n\x08"));
        }
    }
}

#[test]
fn a_reused_palette_can_cost_less_than_one_pen_change_per_cell() {
    let mut h = Harness::new(40, 1);
    let pens = [Color::Rgb(100, 200, 100), Color::Rgb(200, 100, 100)]
        .map(|c| h.canvas.pen(&Style::new().fg(c)));
    h.render();
    for x in 0..24 {
        h.canvas.put_str(x, 0, "x", pens[usize::from(x % 2)]);
    }
    let bytes = h.render();
    assert_eq!(bytes.iter().filter(|&&b| b == b'm').count(), 2);
    h.assert_shown("two interleaved colors");
}

#[test]
fn a_changed_gap_invalidates_a_cached_approach() {
    let mut h = Harness::new(40, 2);
    h.renderer
        .set_optimizations(Optimizations::TABS | Optimizations::ONLCR);
    h.render();
    for x in [9, 17, 25] {
        h.canvas.put_str(x, 0, "a", Pen::DEFAULT);
    }
    assert_eq!(h.render(), b"\t a\t a\t a");
    let red = h.canvas.pen(&Style::new().fg(Color::Red));
    h.canvas.put_str(8, 0, "!", red);
    h.render();
    h.out.clear();
    h.renderer.place_cursor(&h.canvas, &mut h.out, 0, 0);
    h.feed();
    for x in [9, 17, 25] {
        h.canvas.put_str(x, 0, "b", Pen::DEFAULT);
    }
    h.render();
    h.assert_shown("the first tab stop now has its own pen");
}

#[test]
fn a_gap_can_straddle_the_pen_change_and_contain_a_wide_scalar() {
    let mut h = Harness::new(40, 1);
    let red = h.canvas.pen(&Style::new().fg(Color::Red));
    let blue = h.canvas.pen(&Style::new().fg(Color::Blue));
    h.canvas.put_str(1, 0, "a", red);
    h.canvas.put_str(2, 0, "b", blue);
    h.canvas.put_str(4, 0, "界", blue);
    h.render();
    h.canvas.put_str(0, 0, "X", red);
    h.canvas.put_str(3, 0, "Y", blue);
    h.canvas.put_str(6, 0, "Z", blue);
    assert_sent!(
        h.render(),
        "\r",
        Style::new().fg(Color::Red),
        "Xa",
        Style::new().fg(Color::Blue),
        "bY界Z"
    );
    h.assert_shown("unchanged glyphs on both sides of SGR");
}

#[test]
fn adjacent_rows_can_pay_for_a_scroll_without_a_vote() {
    let mut h = Harness::new(96, 5);
    let selected = h.canvas.pen(&Style::new().reverse());
    let label = " feature/terminal-rendering    9421    in review     updated three minutes ago ";
    for (frame, active) in [1, 2, 1].into_iter().enumerate() {
        for y in 1..=2 {
            let pen = if y == active { selected } else { Pen::DEFAULT };
            h.canvas.put_str(0, y, label, pen);
        }
        let bytes = h.render().to_vec();
        h.assert_shown("adjacent selection");
        if frame > 0 {
            assert!(bytes.len() < label.len() + 40, "{bytes:?}");
            assert_eq!(h.vt.screen().cursor_position(), (2, label.len() as u16));
        }
    }
}

#[test]
fn scrolling_can_cross_an_edited_row() {
    let mut h = Harness::new(88, 14);
    // Every row has a distinct body, as in a paged list. The renderer
    // must repair the edited row even outside its original damage.
    let labels: Vec<_> = (0..15u8)
        .map(|y| {
            (0..70u8)
                .map(|x| char::from(b'a' + ((x as u16 * (y as u16 + 1) + y as u16) % 26) as u8))
                .collect::<String>()
        })
        .collect();
    for (y, label) in labels.iter().take(14).enumerate() {
        h.canvas.put_str(0, y as u16, label, Pen::DEFAULT);
    }
    h.render();
    for y in 0..14u16 {
        if y == 6 {
            h.canvas.put_str(12, y, "!", Pen::DEFAULT);
        } else {
            h.canvas
                .put_str(0, y, &labels[usize::from(y) + 1], Pen::DEFAULT);
        }
    }
    let n = h.render().len();
    h.assert_shown("scroll with a pinned and partly edited row");
    assert!(n < 190, "wrote {n} bytes");
}

#[test]
fn a_return_move_beats_pinning_the_last_mark() {
    let mut h = Harness::new(40, 10);
    h.onlcr = false;
    h.renderer.set_placement(Placement::Shared);
    h.canvas.unpaint();
    h.vt.process(&[b'#'; 400]);
    h.renderer.set_optimizations(
        Optimizations::BS | Optimizations::TABS | Optimizations::CHA | Optimizations::VPA,
    );
    h.renderer.reset_pen(&mut h.out);
    h.renderer.place_cursor(&h.canvas, &mut h.out, 0, 0);
    h.feed();
    let pen = h.canvas.pen(&Style::new().fg(Color::Rgb(100, 200, 100)));
    for (x, y) in [(3, 2), (37, 2), (4, 3), (25, 3), (15, 4), (24, 4)] {
        h.canvas.put_str(x, y, "x", pen);
    }
    // The independent subset solver in render_routes prices the cheapest
    // path ending at the last mark at 48 bytes. A return saves two.
    assert_eq!(h.render().len(), 46);
    h.assert_shown("free final mark");
    assert_eq!(h.vt.screen().cursor_position(), (4, 25));
    h.canvas.put_str(25, 4, "!", pen);
    assert_eq!(h.render(), b"!");
}

#[test]
fn rows_are_disjoint_and_only_yielded_rows_are_damaged() {
    let mut glyphs = [Glyph::SPACE; 60];
    let mut pens = [Pen::DEFAULT; 60];
    let start = glyphs.as_ptr();
    let mut grid = Canvas::from_planes(10, 6, &mut glyphs[..], &mut pens[..]).unwrap();
    let mut renderer = Renderer::new();
    let mut bytes = Vec::new();
    renderer.render(&mut grid, &mut bytes);
    bytes.clear();
    let (mut top, mut bottom) = grid.rows_mut().split_at(3);
    std::thread::scope(|scope| {
        scope.spawn(move || top.nth(1).unwrap().0.fill(Glyph::ascii(b'a').unwrap()));
        bottom.next().unwrap().0.fill(Glyph::ascii(b'b').unwrap());
    });
    assert_eq!(grid.damage.iter().filter(|s| s.changed()).count(), 2);
    renderer.render(&mut grid, &mut bytes);
    let mut vt = vt100::Parser::new(6, 10, 0);
    vt.process(&bytes);
    assert_eq!(vt.screen().rows(0, 10).nth(1).unwrap(), "aaaaaaaaaa");
    assert_eq!(vt.screen().rows(0, 10).nth(3).unwrap(), "bbbbbbbbbb");
    let (g, p) = grid.into_planes();
    assert_eq!(g.as_ptr(), start);
    assert!(Canvas::from_planes(10, 5, g, p).is_none());
    let mut empty = Canvas::new(0, 3);
    assert_eq!(empty.rows_mut().count(), 3);
    renderer.render(&mut empty, &mut bytes);
}

#[test]
fn a_repeated_link_has_one_table_owner() {
    let mut grid = Canvas::new(1, 1);
    let url = link("https://example.com");
    let pen = grid.linked_pen(&Style::new(), &url);
    for _ in 0..100 {
        assert_eq!(grid.linked_pen(&Style::new(), &url), pen);
    }
    assert_eq!(Arc::strong_count(&url), 2);
    grid.compact();
    assert_eq!(Arc::strong_count(&url), 1);
}

#[test]
fn swapping_planes_keeps_history_and_returns_the_original_allocations() {
    let (mut a, mut b) = ([Glyph::SPACE; 4], [Pen::DEFAULT; 4]);
    let (ga, pa) = (a.as_ptr(), b.as_ptr());
    let mut grid = Canvas::from_planes(4, 1, &mut a[..], &mut b[..]).unwrap();
    let mut renderer = Renderer::new();
    let mut out = Vec::new();
    renderer.set_color_profile(Profile::Ansi256);
    grid.put_str(0, 0, "test", Pen::DEFAULT);
    renderer.render(&mut grid, &mut out);
    out.clear();

    let next = *b"test";
    let mut glyphs = next.map(|b| Glyph::ascii(b).unwrap());
    let mut pens = [Pen::DEFAULT; 4];
    let (mut g, mut p) = (&mut glyphs[..], &mut pens[..]);
    let (gb, pb) = (g.as_ptr(), p.as_ptr());
    let mut short = [Pen::DEFAULT; 3];
    assert!(!grid.swap_planes(&mut g, &mut &mut short[..]));
    assert_eq!(g.as_ptr(), gb);
    assert!(!grid.damaged());
    assert!(grid.swap_planes(&mut g, &mut p));
    assert_eq!((g.as_ptr(), p.as_ptr()), (ga, pa));
    renderer.render(&mut grid, &mut out);
    assert!(out.is_empty());

    g[3] = Glyph::ascii(b'!').unwrap();
    p[3] = Pen::inline(&Style::new().fg(Color::Rgb(22, 90, 142))).unwrap();
    assert!(grid.swap_planes(&mut g, &mut p));
    assert_eq!((g.as_ptr(), p.as_ptr()), (gb, pb));
    renderer.render(&mut grid, &mut out);
    assert_eq!(
        renderer.term.shown.pens[3],
        grid.planes.pens[3].reduced(Profile::Ansi256)
    );
    assert!(out.ends_with(b"!"));
    assert!(!holds(&out, &seq![Cup::new(0, 0), Ed::Below]));
}

#[test]
fn caret_can_replay_the_shown_text_but_never_the_next_frame() {
    let mut h = Harness::new(24, 2);
    h.canvas.put_str(0, 0, "cargo run", Pen::DEFAULT);
    h.render();
    h.out.clear();
    h.renderer.place_cursor(&h.canvas, &mut h.out, 2, 0);
    h.feed();
    h.canvas.put_str(2, 0, "XX", Pen::DEFAULT);
    h.out.clear();
    h.renderer.place_cursor(&h.canvas, &mut h.out, 4, 0);
    assert_eq!(h.out, b"rg");
    h.feed();
    assert_eq!(h.vt.screen().rows(0, 24).next().unwrap(), "cargo run");
    assert_eq!(h.vt.screen().cursor_position(), (0, 4));
    h.render();
    h.assert_shown("pending paint after caret");
}

#[test]
fn caret_skips_foreign_text_styled_text_and_partial_wide_cells() {
    let mut h = Harness::new(24, 2);
    h.renderer.set_placement(Placement::Shared);
    h.canvas.unpaint();
    let red = h.canvas.pen(&Style::new().fg(Color::Red));
    h.canvas.put_str(3, 0, "a", red);
    h.canvas.put_str(4, 0, "中文", Pen::DEFAULT);
    h.render();
    h.renderer.reset_pen(&mut h.out);
    for (a, b) in [(0, 1), (3, 4), (4, 5), (5, 6)] {
        h.renderer.place_cursor(&h.canvas, &mut h.out, a, 0);
        h.out.clear();
        h.renderer.place_cursor(&h.canvas, &mut h.out, b, 0);
        assert_sent!(h.out, Cuf::new(1));
    }
}

#[test]
fn a_parked_caret_is_saved_and_restored_where_that_is_shorter() {
    let mut h = Harness::new(80, 24);
    h.renderer.set_placement(Placement::Fullscreen);
    h.renderer
        .set_optimizations(Optimizations::modern() | Optimizations::SC_RC);
    h.renderer.set_reset_style(true);
    h.renderer.set_cursor_position((40, 9));
    let red = h.canvas.pen(&Style::new().fg(Color::Red));
    let link = h
        .canvas
        .linked_pen(&Style::new(), &link("https://example.com"));
    let mut tick = |x, y, text: &str, pen| {
        h.canvas.put_str(x, y, text, pen);
        let out = h.render().to_vec();
        h.assert_shown(text);
        assert_eq!(h.vt.screen().cursor_position(), (9, 40), "{text}");
        assert!(h.vt.screen().fgcolor() == vt100::Color::Default, "{text}");
        out
    };
    tick(0, 0, "first", Pen::DEFAULT);
    let saved = |out: &[u8]| out.starts_with(&seq![Decsc]) && out.ends_with(&seq![Decrc]);
    // One restore stands for the move and the reset.
    let red_fg = Style::new().fg(Color::Red);
    assert_sent!(
        tick(79, 23, "1", red),
        Decsc,
        Cup::new(23, 79),
        red_fg,
        "1",
        Decrc
    );
    assert!(saved(&tick(70, 23, "2", Pen::DEFAULT)));
    // Beside the caret the way back is shorter, and a link has to be closed
    // by its own sequence.
    assert!(!saved(&tick(41, 9, "3", Pen::DEFAULT)));
    assert!(!saved(&tick(70, 23, "4", link)));
    // A band shares the saved cursor with whatever else is on the screen.
    h.renderer.set_placement(Placement::Inline);
    h.render();
    h.canvas.put_str(79, 23, "5", red);
    assert!(!holds(h.render(), &seq![Decsc]));
}

#[test]
fn history_budget_can_change_without_repainting_the_input() {
    use crate::renderer::History;
    let mut h = Harness::new(32, 4);
    h.renderer.set_history(History::Damage);
    let red = h.canvas.pen(&Style::new().fg(Color::Red));
    h.canvas.put_str(0, 0, "hello there", red);
    h.canvas.put_str(2, 1, "漢字e\u{301}🙂", Pen::DEFAULT);
    h.render();
    h.assert_shown("initial direct frame");
    assert!(h.renderer.term.shown.glyphs.is_empty());
    h.canvas.put_str(0, 0, "hello there", red);
    assert!(h.render().is_empty());
    h.canvas.put_str(0, 0, "hello There", red);
    h.canvas.put_str(3, 1, "!", red);
    h.render();
    h.assert_shown("overwritten wide owner");
    h.renderer.forget_cells(5, 1, 1);
    h.canvas.touch_columns(5, 1, 1);
    assert!(!h.render().is_empty());
    h.assert_shown("damaged continuation");
    for history in [History::Retained, History::Damage] {
        h.renderer.set_history(history);
        h.render();
        h.assert_shown("history switch");
        assert_eq!(
            h.renderer.term.shown.pens.is_empty(),
            history == History::Damage
        );
        assert!(h.render().is_empty());
    }
}

#[test]
fn caller_storage_is_returned_intact_on_error_and_keeps_exact_pens_on_success() {
    use crate::renderer::{History, RowDamage};
    let mut g = [Glyph::SPACE; 8];
    let mut p = [Pen::DEFAULT; 8];
    let mut d = [RowDamage::CLEAN; 2];
    let ids = (g.as_ptr(), p.as_ptr(), d.as_ptr());
    let (g, p, d) = Canvas::try_from_storage(8, 1, &mut g[..], &mut p[..], &mut d[..])
        .err()
        .unwrap();
    assert_eq!((g.as_ptr(), p.as_ptr(), d.as_ptr()), ids);
    let mut f = Canvas::try_from_storage(4, 2, g, p, d).unwrap();
    let mut renderer = Renderer::new();
    let raw = f.pen(&Style::new().fg(Color::Rgb(41, 87, 204)));
    f.put_str(0, 0, "blue", raw);
    let mut out = Vec::new();
    for history in [History::Retained, History::Damage] {
        renderer.set_history(history);
        renderer.set_color_profile(Profile::Ansi);
        renderer.render(&mut f, &mut out);
        assert_eq!(f.get(0, 0).unwrap().1, raw);
        out.clear();
        renderer.set_color_profile(Profile::TrueColor);
        renderer.render(&mut f, &mut out);
        assert!(String::from_utf8_lossy(&out).contains("38;2;41;87;204"));
    }
    let (g, p, d) = f.into_storage();
    assert_eq!((g.as_ptr(), p.as_ptr(), d.as_ptr()), ids);
    assert_eq!(p[3], raw);
    assert!(d.iter().all(|s| !s.changed()));
}

#[test]
fn history_free_updates_leave_unknown_gaps_and_unpainted_rows_alone() {
    let mut h = Harness::new(20, 3);
    h.renderer.set_placement(Placement::Shared);
    h.canvas.unpaint();
    h.renderer.set_history(crate::renderer::History::Damage);
    h.vt.process(&[b'#'; 60]);
    h.canvas.put_str(1, 1, "abcdefgh", Pen::DEFAULT);
    h.canvas.put_str(16, 1, "end", Pen::DEFAULT);
    h.render();
    h.assert_shown("foreign gap between touched spans");
}
