# uncurses-glyph

The `vg` module constructs typed fills, strokes, gradients, transforms, and clips.
`vg::Glyph` owns the encoded data. Its `as_payload()` method borrows that data for
core writers or a `GlyphMap`.

Run `cargo run -p examples --example glyph_map -- --dump` to inspect two
constructed icons. Run the example without `--dump` to display them in a terminal.

Enable the optional `svg` feature to convert SVG documents with
`uncurses_glyph::svg::from_str`. It returns an owned `vg::Glyph`.
The converter supports basic shapes, paths, presentation attributes, transforms,
linear and radial gradients, and single-path clips. It reports unsupported
content, including stylesheets, text, images, group opacity, and nested clips.
References stay within the document, and image resolvers stay disabled.
Content outside the SVG viewport receives a rectangular clip. The converter
reports an error when that clip requires nested clips or exceeds 128 layers.
The terminal checks path geometry against the protocol limits.

Run `cargo run -p examples --features svg --example glyph_svg -- --dump`
to inspect a converted SVG. Run it without `--dump` to display the icon or its
text fallback.

A codepoint map for [Glyph Protocol](https://github.com/raphamorim/rio/blob/main/specs/glyph-protocol.md)
registrations, built on [`uncurses`](../uncurses/).

`GlyphMap` keys each registration by its codepoint in the registration block,
`U+100000` through `U+1003FF`. `insert` picks the lowest free codepoint, and
`insert_at` takes a codepoint that you choose. Both return the codepoint. A
codepoint outside the block is an error.

The map writes requests through `uncurses::ansi::glyph`. Draw a registered
codepoint into cells as ordinary text.

```rust
use std::io::Write;

use uncurses::ansi::glyph::GlyphPayload;
use uncurses::screen::Screen;
use uncurses::style::Style;
use uncurses::text::TextSurface;
use uncurses_glyph::GlyphMap;

fn draw<W: Write>(screen: &mut Screen<W>) -> Result<(), Box<dyn std::error::Error>> {
    let mut glyphs = GlyphMap::new();
    let check = glyphs.insert(GlyphPayload::Vg {
        view_box: [0.0, 0.0, 24.0, 24.0],
        layers: "stroke=2.5,fg:M5 12.5L10 17.5L19 6.5",
    })?;

    // Call this after Capabilities::glyph_protocol() lists "vg".
    glyphs.register_all(screen)?;
    screen.set_str((0, 0), &check.to_string(), Style::new());
    screen.render()?;
    Ok(())
}
```

Send registrations only after the terminal reports support. Register every
glyph again after a resume or a terminal reset. Run the
[`glyph_map` example](../examples/examples/glyph_map.rs) with
`cargo run -p examples --example glyph_map`.
