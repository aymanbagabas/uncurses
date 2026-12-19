//! Canvas micro-benchmarks (nightly only), shaped like the `Screen` ones in
//! `renderer/bench/public_screen.rs` so the two renderers compare directly.
//! Like those, the frames are built before timing and copied in each
//! iteration, so the time is the renderer's; the `put_str` benches add
//! measuring and segmenting the text.
//!
//! ```sh
//! RUSTFLAGS="--cfg uncurses_bench" cargo +nightly bench -p uncurses --lib -- canvas_ screen_
//! ```

use super::{Bencher, black_box};

use crate::renderer::{Canvas, Glyph, Pen, Renderer};

const WIDTH: u16 = 80;
const HEIGHT: u16 = 24;

/// Row text for a frame of letters; `shift` moves the rows up.
fn rows(shift: u16) -> Vec<String> {
    (0..HEIGHT)
        .map(|y| {
            (0..WIDTH)
                .map(|x| char::from(b'a' + ((x + (y + shift) % HEIGHT) % 26) as u8))
                .collect()
        })
        .collect()
}

/// Row text for a frame of wide glyphs.
fn wide_rows(shift: u16) -> Vec<String> {
    let glyph = if shift == 0 { "\u{754c}" } else { "\u{8a9e}" };
    vec![glyph.repeat(usize::from(WIDTH / 2)); usize::from(HEIGHT)]
}

/// Row text for a frame of joined emoji, each one cluster two columns wide.
fn grapheme_rows(shift: u16) -> Vec<String> {
    let cluster = if shift == 0 {
        "\u{1f469}\u{200d}\u{1f469}\u{200d}\u{1f467}\u{200d}\u{1f466}"
    } else {
        "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}\u{200d}\u{1f466}"
    };
    vec![cluster.repeat(usize::from(WIDTH / 2)); usize::from(HEIGHT)]
}

fn paint(canvas: &mut Canvas, rows: &[String]) {
    for (y, row) in (0..).zip(rows) {
        canvas.put_str(0, y, row, Pen::DEFAULT);
    }
}

/// A frame's glyph rows, measured and segmented once.
fn glyph_rows(canvas: &mut Canvas, rows: &[String]) -> Vec<Vec<Glyph>> {
    paint(canvas, rows);
    (0..HEIGHT)
        .map(|y| canvas.row_mut(y).unwrap().0.to_vec())
        .collect()
}

fn copy(canvas: &mut Canvas, rows: &[Vec<Glyph>]) {
    for (y, row) in (0..).zip(rows) {
        canvas.row_mut(y).unwrap().0.copy_from_slice(row);
    }
}

fn grapheme_canvas(clusters: bool) -> Canvas {
    let mut canvas = Canvas::new(WIDTH, HEIGHT);
    if clusters {
        canvas.set_width_policy(crate::text::WidthPolicy {
            mode: crate::text::WidthMode::Grapheme,
            eaw_wide: false,
        });
    }
    canvas
}

/// Alternate between two prebuilt frames, copying each in whole.
fn alternate(b: &mut Bencher, first: Vec<String>, second: Vec<String>, clusters: bool) {
    let mut canvas = grapheme_canvas(clusters);
    let mut renderer = Renderer::new();
    let second = glyph_rows(&mut canvas, &second);
    let first = glyph_rows(&mut canvas, &first);
    let mut out = Vec::new();
    renderer.render(&mut canvas, &mut out);
    let mut tick = false;
    b.iter(|| {
        out.clear();
        tick = !tick;
        copy(&mut canvas, if tick { &second } else { &first });
        renderer.render(&mut canvas, &mut out);
        black_box(&out);
    });
}

/// Alternate between two frames painted from text each time.
fn alternate_text(b: &mut Bencher, first: Vec<String>, second: Vec<String>, clusters: bool) {
    let mut canvas = grapheme_canvas(clusters);
    let mut renderer = Renderer::new();
    let mut out = Vec::new();
    paint(&mut canvas, &first);
    renderer.render(&mut canvas, &mut out);
    let mut tick = false;
    b.iter(|| {
        out.clear();
        tick = !tick;
        paint(&mut canvas, if tick { &second } else { &first });
        renderer.render(&mut canvas, &mut out);
        black_box(&out);
    });
}

#[bench]
fn canvas_idle(b: &mut Bencher) {
    let mut canvas = Canvas::new(WIDTH, HEIGHT);
    let mut renderer = Renderer::new();
    let mut out = Vec::new();
    paint(&mut canvas, &rows(0));
    renderer.render(&mut canvas, &mut out);
    b.iter(|| {
        out.clear();
        renderer.render(&mut canvas, &mut out);
        black_box(&out);
    });
}

#[bench]
fn canvas_sparse_text(b: &mut Bencher) {
    let mut canvas = Canvas::new(WIDTH, HEIGHT);
    let mut renderer = Renderer::new();
    let mut out = Vec::new();
    paint(&mut canvas, &rows(0));
    renderer.render(&mut canvas, &mut out);
    let mut tick = false;
    b.iter(|| {
        out.clear();
        tick = !tick;
        canvas.put_str(40, 12, if tick { "x" } else { "y" }, Pen::DEFAULT);
        renderer.render(&mut canvas, &mut out);
        black_box(&out);
    });
}

#[bench]
fn canvas_equal_rebuild(b: &mut Bencher) {
    let mut canvas = Canvas::new(WIDTH, HEIGHT);
    let mut renderer = Renderer::new();
    let first = glyph_rows(&mut canvas, &rows(0));
    let mut out = Vec::new();
    renderer.render(&mut canvas, &mut out);
    b.iter(|| {
        out.clear();
        canvas.clear();
        copy(&mut canvas, &first);
        renderer.render(&mut canvas, &mut out);
        black_box(&out);
    });
}

#[bench]
fn canvas_scroll(b: &mut Bencher) {
    alternate(b, rows(0), rows(1), false);
}

#[bench]
fn canvas_all_cells_changed(b: &mut Bencher) {
    // Every row changes in place: no shift lines the frames up.
    let first = rows(0);
    let second: Vec<String> = first.iter().map(|row| row.to_uppercase()).collect();
    alternate(b, first, second, false);
}

#[bench]
fn canvas_wide_cells_changed(b: &mut Bencher) {
    alternate(b, wide_rows(0), wide_rows(1), false);
}

#[bench]
fn canvas_long_graphemes_changed(b: &mut Bencher) {
    alternate(b, grapheme_rows(0), grapheme_rows(1), true);
}

#[bench]
fn canvas_put_str_scroll(b: &mut Bencher) {
    alternate_text(b, rows(0), rows(1), false);
}

#[bench]
fn canvas_put_str_wide_cells_changed(b: &mut Bencher) {
    alternate_text(b, wide_rows(0), wide_rows(1), false);
}

#[bench]
fn canvas_put_str_long_graphemes_changed(b: &mut Bencher) {
    alternate_text(b, grapheme_rows(0), grapheme_rows(1), true);
}

#[bench]
fn canvas_rgb_per_cell(b: &mut Bencher) {
    let mut canvas = Canvas::new(WIDTH, HEIGHT);
    let mut renderer = Renderer::new();
    let mut out = Vec::new();
    let mut t = 0u8;
    b.iter(|| {
        out.clear();
        t = t.wrapping_add(1);
        for y in 0..HEIGHT {
            let (glyphs, pens) = canvas.row_mut(y).unwrap();
            for (x, (glyph, pen)) in glyphs.iter_mut().zip(pens).enumerate() {
                let style = crate::style::Style::new().bg(crate::color::Color::Rgb(
                    (x as u8).wrapping_mul(3).wrapping_add(t),
                    (y as u8).wrapping_mul(9),
                    t,
                ));
                *glyph = Glyph::SPACE;
                *pen = Pen::inline(&style).unwrap();
            }
        }
        renderer.render(&mut canvas, &mut out);
        black_box(&out);
    });
}
