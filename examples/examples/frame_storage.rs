//! Render from caller-owned storage, allocating nothing per frame.
//!
//! The glyphs, pens and damage records are arrays on the stack. With
//! [`History::Damage`] the renderer keeps no image of the terminal, so the
//! whole state is those arrays and the renderer's cursor and pen.

use uncurses::buffer::SurfaceMut;
use uncurses::renderer::{Canvas, Glyph, History, Pen, Renderer, RowDamage};
use uncurses::style::Style;
use uncurses::terminal::EnvList;
use uncurses::text::TextSurface;

fn main() {
    let mut glyphs = [Glyph::SPACE; 80 * 4];
    let mut pens = [Pen::DEFAULT; 80 * 4];
    let mut damage = [RowDamage::CLEAN; 4];
    let mut canvas =
        Canvas::try_from_storage(80, 4, &mut glyphs[..], &mut pens[..], &mut damage[..]).unwrap();
    let mut renderer = Renderer::new();
    renderer.set_history(History::Damage);
    let env = EnvList::from_pairs([("TERM", "xterm-256color"), ("SSH_TTY", "/dev/pts/2")]);
    renderer.configure_terminal(&env, true);

    let mut out = Vec::with_capacity(1024);
    for label in ["queued", "queued", "served"] {
        out.clear();
        canvas.set_str((0, 0), label, Style::new());
        canvas
            .cell_mut((0, 1).into())
            .unwrap()
            .set_style(Style::new().reverse());
        renderer.render(&mut canvas, &mut out);
        println!("{label} used {} bytes", out.len());
    }
    let (g, _, rows) = canvas.into_storage();
    assert_eq!(g[0], Glyph::ascii(b's').unwrap());
    assert!(rows.iter().all(|row| !row.changed()));
}
