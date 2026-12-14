//! Convert an SVG to `vg`, register it, and draw its codepoint as a cell.
//!
//! Run with `cargo run -p examples --features svg --example glyph_svg`.
//! Press any key to quit. An unsupported terminal shows a text fallback.
//! Use `--dump` to inspect the converted payload without a terminal.

#[path = "support/glyph.rs"]
mod glyph;

use std::io;

fn main() -> io::Result<()> {
    let icon = uncurses_glyph::svg::from_str(include_str!(
        "../../crates/uncurses-glyph/tests/fixtures/icon.svg"
    ))
    .map_err(io::Error::other)?;
    glyph::show(&[("SVG icon", '*')], &[icon])
}
