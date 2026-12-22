---
title: "Raw output"
weight: 10
---

This guide writes terminal output at the lowest level uncurses offers: typed
escape sequences gathered into a byte buffer, and a
[canvas and renderer]({{< relref "../concepts/canvas.md" >}}) that turn
painted cells into the bytes that change the screen. The `frame_demo` example in the
repository puts both together. These samples target the current source.

## Typed sequences

Every sequence is a value. `Cup` moves the cursor, `El` erases part of a line,
`SetMode` sets a terminal mode, and a `&str` is text. The `Sink` trait appends
values to a `Vec<u8>`. A tuple of values is one value, written with a single
capacity check.

```rust
use uncurses::ansi::cursor::Cup;
use uncurses::ansi::emit::Sink;
use uncurses::ansi::mode::{Mode, SetMode};
use uncurses::ansi::screen::El;

fn main() {
    let mut frame = Vec::new();
    frame.emit(SetMode(Mode::BRACKETED_PASTE));
    frame.emit((Cup::new(4, 9), El::Right, "status"));
    assert_eq!(frame, b"\x1b[?2004h\x1b[5;10H\x1b[Kstatus");
}
```

Coordinates are zero-based and sent one-based. Counts such as `Cuu` cannot be
zero, because no sequence moves by zero: `Cuu::new(n)` returns `None` for zero,
and an `Option` writes nothing when it is `None`. A `Style` writes its SGR
opener, and `StyleDiff { from, to }` writes the shortest change between two
styles.

To send one value to any `std::io::Write`, use `emit::write_to`. To format one
as text, use `emit::display`.

## Painting a canvas

Make a pen for each style you draw with, then paint text, single glyphs, or
runs of one glyph. Painting changes memory only.

```rust
use uncurses::color::Color;
use uncurses::renderer::{Canvas, Glyph, Renderer};
use uncurses::style::Style;

fn main() {
    let mut canvas = Canvas::new(40, 3);
    let title = canvas.pen(&Style::new().bold());
    let bar = canvas.pen(&Style::new().bg(Color::Blue));

    canvas.put_str(0, 0, "Downloads", title);
    canvas.fill(0, 1, 30, Glyph::SPACE, bar);

    let mut out = Vec::new();
    Renderer::new().render(&mut canvas, &mut out);
    assert!(!out.is_empty());
}
```

For whole rows of computed content, such as a gradient or an image, borrow a
row's planes and write glyphs and pens directly. A style without an underline
color or hyperlink becomes a pen with `Pen::inline`, which needs no canvas.

```rust
use uncurses::color::Color;
use uncurses::renderer::{Canvas, Glyph, Pen, Renderer};
use uncurses::style::Style;

fn main() {
    let mut canvas = Canvas::new(80, 1);
    if let Some((glyphs, pens)) = canvas.row_mut(0) {
        for (x, (glyph, pen)) in glyphs.iter_mut().zip(pens).enumerate() {
            let shade = (x * 3) as u8;
            *glyph = Glyph::SPACE;
            *pen = Pen::inline(&Style::new().bg(Color::Rgb(shade, 0, 128))).unwrap();
        }
    }
    let mut out = Vec::new();
    Renderer::new().render(&mut canvas, &mut out);
    assert!(out.starts_with(b"\x1b[m\x1b[H\x1b[2J"));
}
```

A row you borrow must stay well formed: a glyph that takes two columns is
followed by one `Glyph::CONTINUATION`.

## Rendering to the terminal

`Renderer::render` appends to a buffer you own, so one write delivers the
frame. The first frame clears the screen. A frame leaves the terminal with
the pen that drew its last change, and the next one goes on from there.
Before anything else writes to the terminal, call `reset_pen`, which writes
the default pen only when the terminal does not have it already.

`set_placement` chooses where frames go. `Placement::Fullscreen`, the
default, owns the screen. `Placement::Inline` draws a band of rows below a
shell prompt, addressed relative to the cursor. `Placement::Shared` draws
only the cells you paint over a screen other output also uses; pair it with
`Canvas::unpaint`, which leaves every cell unpainted until you paint it.

Tell the renderer what the terminal can do:

- `set_optimizations` lists the sequences it may use. The default includes
  `Optimizations::ONLCR`, which assumes the terminal driver turns a line feed
  into a carriage return and a line feed. In raw mode, leave it out so short
  moves down can use a line feed. Add `Optimizations::BS` when backspace moves
  the cursor left, and `Optimizations::TABS` when the terminal keeps its
  default tab stops, every eight columns. `Optimizations::TAB_STOPS` lets the
  renderer set tab stops of its own where a pane's rows start. While
  `Renderer::sets_tab_stops` returns `true`, put back one every eight columns
  before the terminal changes hands, then call `forget_tab_stops`.
  `Optimizations::with_probed` adds what a terminal's answers to a `Probe`
  confirm.
- `set_color_profile` reduces colors for terminals with fewer of them, on the
  way out, so the canvas keeps the colors you painted.

Measure text the way the terminal does with `Canvas::set_width_policy`.

To show a caret after rendering, call `place_cursor`, which moves from where
rendering left the cursor with the shortest sequence. If something else
writes to the terminal, call `forget_pen` and `invalidate_tracked_cursor`, or
`invalidate` to draw everything again.

Pens and glyphs stay valid for the life of the canvas. A long session that
makes many links, underline colors, or clusters can call `Renderer::compact`
to free the ones no frame uses, keeping what the renderer knows, and then
makes again any it kept elsewhere.

## Keeping the terminal clean

A canvas does not enter raw mode or the alt screen. Set those up with
`Terminal` and the mode sequences above, and keep the teardown reachable after
errors, as the `frame_demo` example does.
