//! Construct typed icons, register them, and draw their codepoints as cells.
//!
//! Run with `cargo run -p examples --example glyph_map`.
//! Press any key to quit. Unsupported icons use text fallbacks.
//! Use `--dump` to inspect payloads without a terminal.

#[path = "support/glyph.rs"]
mod glyph;

use std::io;
use uncurses_glyph::vg::{Glyph, Layer, Paint, Solid, Spread, Stop};

fn main() -> io::Result<()> {
    let view_box = [0.0, 0.0, 24.0, 24.0];
    let stops = [
        Stop {
            offset: 0.0,
            color: Solid::Rgba([255, 195, 113, 255]),
        },
        Stop {
            offset: 1.0,
            color: Solid::Rgba([255, 95, 109, 255]),
        },
    ];
    let icons = [
        Glyph::new(
            view_box,
            &[Layer::stroke(
                "M5 12.5L10 17.5L19 6.5",
                2.5,
                Paint::Solid(Solid::Foreground(1.0)),
            )],
        )
        .map_err(io::Error::other)?,
        Glyph::new(
            view_box,
            &[Layer::fill(
                "M12 2A10 10 0 1 1 11.99 2Z",
                Paint::Linear {
                    points: [0.0, 2.0, 0.0, 22.0],
                    spread: Spread::Pad,
                    transform: None,
                    stops: &stops,
                },
            )],
        )
        .map_err(io::Error::other)?,
    ];
    glyph::show(&[("check", '✓'), ("sunset", '●')], &icons)
}
