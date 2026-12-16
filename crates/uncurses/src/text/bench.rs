extern crate test;

use test::{Bencher, black_box};

use crate::buffer::TextBuffer;
use crate::style::Style;
use crate::text::TextSurface;

const LABEL: &str = "Filter:";
const ASCII: &str = "the quick brown fox jumps over the lazy dog ";
const MIXED: &str = "hello 世界 café e\u{301} 😀 ";

fn paint(b: &mut Bencher, s: &str) {
    let mut buffer = TextBuffer::new(120, 1);
    b.iter(|| black_box(&mut buffer).set_str((0, 0), black_box(s), Style::default()));
}

fn width(b: &mut Bencher, s: &str) {
    let buffer = TextBuffer::new(1, 1);
    b.iter(|| black_box(&buffer).str_width(black_box(s)));
}

#[bench]
fn paint_short(b: &mut Bencher) {
    paint(b, LABEL);
}

#[bench]
fn paint_ascii(b: &mut Bencher) {
    paint(b, &ASCII.repeat(2));
}

#[bench]
fn paint_truncated(b: &mut Bencher) {
    paint(b, &ASCII.repeat(100));
}

#[bench]
fn paint_mixed(b: &mut Bencher) {
    paint(b, &MIXED.repeat(4));
}

#[bench]
fn width_short(b: &mut Bencher) {
    width(b, LABEL);
}

#[bench]
fn width_ascii(b: &mut Bencher) {
    width(b, &ASCII.repeat(100));
}

#[bench]
fn width_mixed(b: &mut Bencher) {
    width(b, &MIXED.repeat(100));
}

#[bench]
fn width_ascii_then_mixed(b: &mut Bencher) {
    width(b, &format!("{}{MIXED}", ASCII.repeat(100)));
}
