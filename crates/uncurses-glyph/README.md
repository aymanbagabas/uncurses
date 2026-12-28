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
content, including stylesheets, text, images, and nested clips.
Opacity on a single paint layer folds into its paint alpha.
Opacity on multiple paint layers reports an error.
The initial SVG `color` follows the terminal foreground, including gradient stops.
Explicit color overrides and literal paints remain fixed sRGB colors.
Metadata such as `class`, `aria-*`, `data-*`, and `xml:space` is accepted.
Use presentation attributes for styles. DTDs report an XML error.
References stay within the document, and image resolvers stay disabled.
Content outside the SVG viewport receives a rectangular clip. The converter
wraps unclipped paint runs independently and keeps existing clips whose visible
bounds fit the viewport. It reports an error when nested clips are required
or the result exceeds 128 layers.
Fully transparent and wholly offscreen paint layers are omitted.
Strokes and miter limits must fit the protocol limits; their values stay unchanged.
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

Share one map with all widgets that use the same terminal session.
The map writes requests through `uncurses::ansi::glyph`.
The application checks support and tracks accepted registrations.
Draw a codepoint only after its successful registration reply.

`Probe::new(env)` captures the environment and selects support discovery.
Set `probe.support` to `false` to omit the query.
The probe captures Apple Terminal detection and excludes its incompatible APC query.
`Probe` and `Capabilities` implement the `uncurses::probe::Probe` and
`uncurses::probe::Record` traits.
Pass the probe to `Program::query_capabilities` to send the query and collect the reply.
To share one batch with the core probe, pass `Terminator::Omit` to the first
probe and `Terminator::PrimaryDa` to the last, as the `glyph` example does.
`Record::record` accepts late support updates and leaves registration state to the application.

```rust
use std::io::Write;

use uncurses::ansi::glyph::GlyphPayload;
use uncurses::event::GlyphReply;
use uncurses::screen::Screen;
use uncurses::style::Style;
use uncurses::text::TextSurface;
use uncurses_glyph::{Capabilities, GlyphMap};

fn register<W: Write>(
    screen: &mut Screen<W>,
    caps: &Capabilities,
) -> Result<Option<char>, Box<dyn std::error::Error>> {
    let supports_vg = caps.support()
        .is_some_and(|support| support.formats.iter().any(|format| format == "vg"));
    if !supports_vg {
        return Ok(None);
    }

    let mut glyphs = GlyphMap::new();
    let check = glyphs.insert(GlyphPayload::Vg {
        view_box: [0.0, 0.0, 24.0, 24.0],
        layers: "stroke=2.5,fg:M5 12.5L10 17.5L19 6.5",
    })?;

    glyphs.register_all(screen)?;
    screen.flush()?;
    Ok(Some(check))
}

fn on_reply<W: Write>(
    screen: &mut Screen<W>,
    check: char,
    reply: &GlyphReply,
) -> std::io::Result<()> {
    if let GlyphReply::Register { codepoint, status, .. } = reply
        && *codepoint == check
    {
        let text = if *status == 0 { check } else { '\u{2713}' };
        screen.set_str((0, 0), &text.to_string(), Style::new());
        screen.render()?;
    }
    Ok(())
}
```

Pass the Glyph capability record to `register` after the query deadline or shared Primary DA reply.
Use a fallback when it returns `None`.
Pass matching `Event::Glyph` replies to `on_reply` in the application event loop.
Use a fallback when the reply deadline passes.

After replacement or codepoint reuse, wait for the successful registration reply,
then call `Screen::invalidate()` before rendering.
Register every glyph again after a resume or a terminal reset.
Clear the application's acceptance record at the same time. Run the
[`glyph_map` example](../../examples/examples/glyph_map.rs) with
`cargo run -p examples --example glyph_map`.
