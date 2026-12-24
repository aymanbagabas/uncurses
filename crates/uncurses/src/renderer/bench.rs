//! Renderer micro-benchmarks (nightly only).
//!
//! These run against the crate-private renderer internals through the
//! built-in libtest harness, so `CellEncoder` and `RenderBuffer` never need to
//! be exposed outside the crate. Build and run them with:
//!
//! ```sh
//! RUSTFLAGS="--cfg uncurses_bench" cargo +nightly bench
//! ```
//!
//! On a stable toolchain this module is not compiled at all, so it has no
//! effect on normal builds, tests, or downstream consumers.

extern crate test;

mod canvas;
mod public_screen;

use test::{Bencher, black_box};

use crate::cell::Cell;
use crate::renderer::{CellEncoder, RenderBuffer};

const WIDTH: u16 = 80;
const HEIGHT: u16 = 24;

fn filled_buffer(offset: u8) -> RenderBuffer {
    let mut buf = RenderBuffer::new(WIDTH, HEIGHT);
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let ch = char::from(b'a' + ((x as u8 + y as u8 + offset) % 26));
            buf.set_cell((x, y), &Cell::new(ch.to_string(), 1));
        }
    }
    buf
}

fn shifted_up_buffer() -> RenderBuffer {
    let mut buf = RenderBuffer::new(WIDTH, HEIGHT);
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            let source_y = (y + 1) % HEIGHT;
            let ch = char::from(b'a' + ((x as u8 + source_y as u8) % 26));
            buf.set_cell((x, y), &Cell::new(ch.to_string(), 1));
        }
    }
    buf
}

fn prime(renderer: &mut CellEncoder, buf: &mut RenderBuffer, out: &mut Vec<u8>) {
    renderer.render(out, buf).unwrap();
    out.clear();
}

/// Run a swap-and-render loop between two prepared frames, optionally mutating
/// the renderer before each render (e.g. to force a clear).
fn bench_swap_render(
    b: &mut Bencher,
    mut renderer: CellEncoder,
    mut current: RenderBuffer,
    mut next: RenderBuffer,
    mut before_render: impl FnMut(&mut CellEncoder),
) {
    let mut out = Vec::with_capacity(16 * 1024);
    prime(&mut renderer, &mut current, &mut out);

    b.iter(|| {
        std::mem::swap(black_box(&mut current), black_box(&mut next));
        out.clear();
        before_render(black_box(&mut renderer));
        black_box(renderer.render(black_box(&mut out), black_box(&mut current))).unwrap();
        black_box(&out);
    });
}

#[bench]
fn full_frame_no_changes(b: &mut Bencher) {
    let mut first = filled_buffer(0);
    let mut second = first.clone();
    first.clear_touched();
    second.clear_touched();

    let mut renderer = CellEncoder::new();
    let mut out = Vec::with_capacity(16 * 1024);
    let mut initial = filled_buffer(0);
    prime(&mut renderer, &mut initial, &mut out);

    b.iter(|| {
        std::mem::swap(black_box(&mut first), black_box(&mut second));
        out.clear();
        black_box(renderer.render(black_box(&mut out), black_box(&mut first))).unwrap();
        black_box(&out);
    });
}

#[bench]
fn full_frame_all_cells_changed(b: &mut Bencher) {
    bench_swap_render(
        b,
        CellEncoder::new(),
        filled_buffer(0),
        filled_buffer(1),
        |_| {},
    );
}

#[bench]
fn single_cell_change(b: &mut Bencher) {
    let mut first = filled_buffer(0);
    let mut second = first.clone();
    first.clear_touched();
    second.clear_touched();
    first.set_cell((WIDTH / 2, HEIGHT / 2), &Cell::new("0", 1));
    second.set_cell((WIDTH / 2, HEIGHT / 2), &Cell::new("1", 1));

    bench_swap_render(b, CellEncoder::new(), first, second, |_| {});
}

#[bench]
fn scroll_shift_up_by_1(b: &mut Bencher) {
    // Scroll detection is fullscreen-only and requires synchronized output,
    // so a bare `CellEncoder::new()` never reaches it and this measures a plain
    // redraw instead of the path it names.
    let mut r = CellEncoder::new();
    r.set_fullscreen(true);
    r.set_sync_output(true);
    bench_swap_render(b, r, filled_buffer(0), shifted_up_buffer(), |_| {});
}

#[bench]
fn force_clear_frame(b: &mut Bencher) {
    bench_swap_render(
        b,
        CellEncoder::new(),
        filled_buffer(0),
        filled_buffer(0),
        |renderer| renderer.request_clear(),
    );
}

/// Resize alternates between two shapes that change both dimensions, so each
/// iteration keeps a corner of cells and blanks the rest.
#[bench]
fn buffer_resize_alternating(b: &mut Bencher) {
    let mut buf = filled_buffer(0);
    let mut grow = true;
    b.iter(|| {
        let (width, height) = if grow {
            (WIDTH + 40, HEIGHT + 8)
        } else {
            (WIDTH, HEIGHT)
        };
        buf.resize(width, height);
        grow = !grow;
        black_box(&buf);
    });
}
