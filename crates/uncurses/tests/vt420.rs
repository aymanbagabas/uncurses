//! VT420 editing: a pane beside a sidebar scrolls by copying its cells, or
//! inside left and right margins, and the terminal shows every frame.

#[path = "support/emu.rs"]
mod emu;

use uncurses::renderer::{Canvas, Optimizations, Placement, Renderer};
use uncurses::style::Style;

const W: u16 = 40;
const H: u16 = 12;
const SIDEBAR: u16 = 10;

/// Row `y` of a frame whose pane is scrolled `offset` lines: a sidebar
/// entry that stays, a border, and a line of the pane.
fn row(y: u16, offset: usize) -> String {
    let line: String = "abcdefghijklmnopqrstuvwxyz0123456789"
        .chars()
        .cycle()
        .skip((usize::from(y) + offset) * 7 % 36)
        .take(usize::from(W - SIDEBAR - 1))
        .collect();
    format!("{:<10}│{line}", format!("file-{y:02}"))
}

/// The bytes of the second frame, after the pane scrolls a line, and the
/// terminal both frames left.
fn scroll_pane(optimizations: Optimizations) -> (Vec<u8>, emu::Emu) {
    let mut canvas = Canvas::new(W, H);
    let mut renderer = Renderer::new();
    renderer.set_placement(Placement::Fullscreen);
    renderer.set_optimizations(optimizations);
    let mut term = emu::Emu::new(usize::from(W), usize::from(H), false);
    let pen = canvas.pen(&Style::new());
    let mut out = Vec::new();
    for offset in 0..2 {
        for y in 0..H {
            canvas.put_str(0, y, &row(y, offset), pen);
        }
        out.clear();
        renderer.render(&mut canvas, &mut out);
        term.feed(&out);
        for y in 0..H {
            assert_eq!(
                term.row_text(usize::from(y)),
                row(y, offset),
                "row {y}: {:?}",
                out.escape_ascii().to_string()
            );
        }
    }
    assert!(term.unknown.is_empty(), "{:?}", term.unknown);
    (out, term)
}

#[test]
fn a_pane_scrolls_by_copying_its_cells() {
    let (out, _) = scroll_pane(Optimizations::modern() | Optimizations::RECT);
    let out = out.escape_ascii().to_string();
    assert!(out.contains("$v"), "{out}");
    assert!(!out.contains("file-"), "the sidebar stays: {out}");
}

#[test]
fn a_pane_scrolls_inside_left_and_right_margins() {
    let (out, _) = scroll_pane(Optimizations::modern() | Optimizations::SLRM);
    let out = out.escape_ascii().to_string();
    assert!(
        out.contains("\\x1b[?69h") && out.contains("\\x1b[?69l"),
        "{out}"
    );
    assert!(!out.contains("file-"), "the sidebar stays: {out}");
}

#[test]
fn without_vt420_editing_the_pane_is_redrawn() {
    let (plain, _) = scroll_pane(Optimizations::modern());
    let text = plain.escape_ascii().to_string();
    assert!(!text.contains("$v") && !text.contains("?69h"), "{text}");
    let (copied, _) = scroll_pane(Optimizations::modern() | Optimizations::RECT);
    assert!(
        copied.len() * 4 < plain.len(),
        "{} against {}",
        copied.len(),
        plain.len()
    );
}
