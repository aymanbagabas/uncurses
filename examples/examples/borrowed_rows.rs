//! Paint disjoint bands of rows on two threads, then render once.
//!
//! [`Canvas::rows_mut`] lends whole rows with their damage records; splitting
//! it hands each thread its own rows, so painting needs no lock, and the
//! borrow ends before the canvas can be rendered.

use std::{io, thread};
use uncurses::renderer::{Canvas, Glyph, Pen, Renderer, RowsMut};

fn stripe(rows: RowsMut<'_>, glyph: Glyph) {
    for (glyphs, pens) in rows {
        glyphs.fill(glyph);
        pens.fill(Pen::DEFAULT);
    }
}

fn main() -> io::Result<()> {
    let mut glyphs = [Glyph::SPACE; 80 * 24];
    let mut pens = [Pen::DEFAULT; 80 * 24];
    let mut canvas = Canvas::from_planes(80, 24, &mut glyphs[..], &mut pens[..]).unwrap();
    let mut renderer = Renderer::new();
    let mut out = Vec::with_capacity(4096);
    let (a, b) = (Glyph::ascii(b'a').unwrap(), Glyph::ascii(b'b').unwrap());
    for _ in 0..2 {
        let rows = canvas.rows_mut();
        let mid = rows.len() / 2;
        let (top, bottom) = rows.split_at(mid);
        thread::scope(|scope| {
            scope.spawn(move || stripe(top, a));
            stripe(bottom, b);
        });
        out.clear();
        renderer.render(&mut canvas, &mut out);
        println!("{} bytes", out.len());
    }
    Ok(())
}
