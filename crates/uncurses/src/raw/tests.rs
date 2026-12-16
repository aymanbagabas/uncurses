//! Rendering checked against an independent terminal emulator.
//!
//! Each case paints frames, renders them, feeds the bytes to `vt100`, and
//! compares every cell the emulator shows with the painted frame: its text,
//! its width, its colors, and the attributes `vt100` tracks (bold, italic,
//! inverse, and underline).

use std::sync::Arc;

use super::{Canvas, Glyph, Pen};
use crate::color::Color;
use crate::style::{Link, Style, UnderlineStyle};

/// A canvas and the emulator its output feeds.
struct Harness {
    canvas: Canvas,
    vt: vt100::Parser,
    out: Vec<u8>,
}

impl Harness {
    fn new(width: u16, height: u16) -> Self {
        Self {
            canvas: Canvas::new(width, height),
            vt: vt100::Parser::new(height, width, 0),
            out: Vec::new(),
        }
    }

    /// Render, feed the emulator, and return the bytes.
    fn render(&mut self) -> &[u8] {
        self.out.clear();
        self.canvas.render(&mut self.out);
        self.vt.process(&self.out);
        &self.out
    }

    /// Assert the emulator shows the painted frame.
    #[track_caller]
    fn assert_shown(&self, context: &str) {
        let screen = self.vt.screen();
        for y in 0..self.canvas.height() {
            for x in 0..self.canvas.width() {
                let (glyph, pen) = self.canvas.get(x, y).unwrap();
                let cell = screen.cell(y, x).unwrap();
                let fail =
                    |what: &str| panic!("{what} differs at ({x}, {y}) {context}\n{}", self.dump());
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
                let has = |flag| style.attrs.contains(flag);
                use crate::style::AttrFlags as A;
                let checks = [
                    ("text", shown == &*text),
                    ("width", cell.is_wide() == (glyph.width() == 2)),
                    ("fg", cell.fgcolor() == vt_color(style.fg)),
                    ("bg", cell.bgcolor() == vt_color(style.bg)),
                    ("bold", cell.bold() == has(A::BOLD)),
                    ("italic", cell.italic() == has(A::ITALIC)),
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
                    .map(|x| self
                        .canvas
                        .text(self.canvas.get(x, y).unwrap().0)
                        .to_string())
                    .collect::<String>())
                .collect::<Vec<_>>()
                .join("\n"),
            self.vt.screen().contents(),
            String::from_utf8_lossy(&self.out),
        )
    }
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
        match next(state) % 10 {
            0 => canvas.clear(),
            1 => {
                let len = (next(state) % u64::from(w)) as u16;
                let glyph = [
                    Glyph::SPACE,
                    Glyph::ascii(b'#').unwrap(),
                    Glyph::scalar('\u{4e2d}', 2).unwrap(),
                ][(next(state) % 3) as usize];
                canvas.fill(x, y, len, glyph, pen);
            }
            2 => canvas.put(x, y, Glyph::scalar('\u{ff21}', 2).unwrap(), pen),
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
            h.canvas.render(&mut h.out);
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
    assert_eq!(h.render(), b"\x1b[13;41Hx");
    h.assert_shown("single change");
}

#[test]
fn a_blank_tail_is_erased_instead_of_written() {
    let mut h = Harness::new(80, 2);
    let blue = h.canvas.pen(&Style::new().bg(Color::Blue));
    h.canvas.put_str(0, 0, &"x".repeat(80), Pen::DEFAULT);
    h.render();
    h.canvas.fill(10, 0, 70, Glyph::SPACE, blue);
    // The cursor waits past the last column, so a carriage return and a
    // forward move beat an absolute one.
    assert_eq!(h.render(), b"\r\x1b[10C\x1b[44m\x1b[K\x1b[m");
    h.assert_shown("blank tail");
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
    h.vt.set_size(2, 8);
    h.render();
    h.assert_shown("resized");
    assert_eq!(h.canvas.get(7, 1).unwrap().0, Glyph::SPACE);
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
        let pens = pens(&mut h.canvas);
        for frame in 0..200 {
            if next(&mut state).is_multiple_of(50) {
                width = 1 + (next(&mut state) % 90) as u16;
                height = 1 + (next(&mut state) % 30) as u16;
                h.canvas.resize(width, height);
                h.vt.set_size(height, width);
            }
            if next(&mut state).is_multiple_of(97) {
                h.canvas.invalidate();
            }
            paint_randomly(&mut h.canvas, &pens, &mut state);
            h.render();
            h.assert_shown(&format!("round {round} {width}x{height} frame {frame}"));
        }
    }
}
