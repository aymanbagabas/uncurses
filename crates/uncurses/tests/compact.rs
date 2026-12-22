//! Shorter ways to say the same: a box's lines in DEC Special Graphics, and
//! the terminal shows every frame.

#[path = "support/emu.rs"]
mod emu;

use uncurses::renderer::{Canvas, Optimizations, Placement, Renderer};
use uncurses::style::Style;

const W: u16 = 40;
const H: u16 = 12;

/// A renderer beside the terminal it writes to.
struct Shown {
    canvas: Canvas,
    renderer: Renderer,
    term: emu::Emu,
}

impl Shown {
    fn new(optimizations: Optimizations) -> Self {
        let mut renderer = Renderer::new();
        renderer.set_placement(Placement::Fullscreen);
        renderer.set_optimizations(optimizations);
        Self {
            canvas: Canvas::new(W, H),
            renderer,
            term: emu::Emu::new(usize::from(W), usize::from(H), false),
        }
    }

    /// Draw `rows`, check the terminal shows them, and return the bytes.
    fn show(&mut self, rows: &[String]) -> Vec<u8> {
        let pen = self.canvas.pen(&Style::new());
        for (y, row) in (0..).zip(rows) {
            self.canvas.put_str(0, y, row, pen);
        }
        let mut out = Vec::new();
        self.renderer.render(&mut self.canvas, &mut out);
        self.term.feed(&out);
        for (y, row) in rows.iter().enumerate() {
            assert_eq!(
                self.term.row_text(y),
                row.trim_end(),
                "row {y}: {:?}",
                out.escape_ascii().to_string()
            );
        }
        assert!(self.term.unknown.is_empty(), "{:?}", self.term.unknown);
        out
    }
}

/// A box around the screen with `text` on its second row.
fn boxed(text: &str) -> Vec<String> {
    let inner = usize::from(W) - 2;
    let mut rows = vec![format!("┌{}┐", "─".repeat(inner))];
    rows.push(format!("│{text:<inner$}│"));
    rows.extend((2..H - 1).map(|_| format!("│{}│", " ".repeat(inner))));
    rows.push(format!("└{}┘", "─".repeat(inner)));
    rows
}

fn count(out: &[u8], text: &str) -> usize {
    out.windows(text.len())
        .filter(|w| *w == text.as_bytes())
        .count()
}

#[test]
fn a_box_goes_out_in_dec_special_graphics() {
    let mut shown = Shown::new(Optimizations::modern() | Optimizations::GRAPHICS);
    let out = shown.show(&boxed("OK"));
    // Capitals draw as themselves in either set: named once, shifted in and
    // out once, and no glyph of the box in UTF-8.
    assert_eq!(count(&out, "\x1b)0"), 1);
    assert_eq!((count(&out, "\x0e"), count(&out, "\x0f")), (1, 1));
    assert_eq!(count(&out, "│") + count(&out, "─"), 0);
    let plain = Shown::new(Optimizations::modern()).show(&boxed("OK"));
    assert!(out.len() < plain.len());
    // Lowercase text inside goes out with G0 in, and so does a restored
    // cursor, which may bring back the shift of its save.
    let mut shown =
        Shown::new(Optimizations::modern() | Optimizations::GRAPHICS | Optimizations::SC_RC);
    shown.renderer.set_cursor_position((5, 1));
    for text in ["one", "two", "three"] {
        shown.show(&boxed(text));
    }
}
