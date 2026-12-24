//! Shorter ways to say the same: a box's lines in DEC Special Graphics, and
//! tab stops where a pane's rows start, and the terminal shows every frame.

#[path = "support/emu.rs"]
mod emu;

use emu::count;
use uncurses::ansi::c0::{SI, SO};
use uncurses::ansi::charset::write_select_charset;
use uncurses::ansi::cursor::Cha;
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

#[test]
fn a_box_goes_out_in_dec_special_graphics() {
    let mut shown = Shown::new(Optimizations::modern() | Optimizations::GRAPHICS);
    let out = shown.show(&boxed("OK"));
    // Capitals draw as themselves in either set: named once, shifted in and
    // out once, and no glyph of the box in UTF-8.
    let mut named = Vec::new();
    write_select_charset(&mut named, b')', b'0').unwrap();
    assert_eq!(count(&out, &named[..]), 1);
    assert_eq!((count(&out, SO), count(&out, SI)), (1, 1));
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

/// A frame whose right pane, from column `PANE`, holds the lines of a log
/// from `start` on, beside a list that stays.
fn panes(start: usize) -> Vec<String> {
    panes_at(PANE, start)
}

/// [`panes`], with the pane from column `pane`.
fn panes_at(pane: u16, start: usize) -> Vec<String> {
    (0..usize::from(H))
        .map(|y| {
            let line: String = (0..usize::from(W - pane))
                .map(|x| char::from(b'a' + ((x * 7 + (y + start) * 3) % 26) as u8))
                .collect();
            let item = format!("item {y}");
            format!("{item:<width$}{line}", width = usize::from(pane))
        })
        .collect()
}

const PANE: u16 = 21;

#[test]
fn a_pane_that_misses_the_default_stops_gets_one() {
    let host = Optimizations::TABS | Optimizations::BS;
    let mut shown = Shown::new(Optimizations::modern() | host | Optimizations::TAB_STOPS);
    let mut plain = Shown::new(Optimizations::modern() | host);
    let (mut ours, mut theirs) = (0, 0);
    for start in 0..4 {
        ours += shown.show(&panes(start)).len();
        theirs += plain.show(&panes(start)).len();
    }
    assert!(shown.renderer.sets_tab_stops());
    assert!(ours < theirs, "{ours} against {theirs}");
    let last = shown.show(&panes(4));
    let text = last.escape_ascii().to_string();
    assert_eq!(count(&last, Cha(PANE)) + count(&last, "D"), 0, "{text}");
    // A pane that moves takes its stop along, clearing the old one with
    // every other: one stop is never cleared alone.
    for start in 0..4 {
        shown.show(&panes_at(29, start));
    }
    // A new size may have reset the stops: none is counted on until they
    // are set again.
    shown.canvas.resize(W, H - 1);
    for start in 5..8 {
        shown.show(&panes(start)[..usize::from(H - 1)]);
    }
    // Put back, they are the default ones again.
    shown.renderer.forget_tab_stops();
    assert!(!shown.renderer.sets_tab_stops());
}
