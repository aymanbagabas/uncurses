---
title: "Canvas"
weight: 11
---

A `Canvas` is the raw renderer: a grid of columns that it compares and turns
into terminal bytes as directly as it can. Where a
[`Screen`]({{< relref "screen.md" >}}) stores a rich cell for every column, a
canvas stores two small numbers per column, and finds what changed by comparing
those numbers. Reach for it when output speed matters more than the screen's
cell model, or when you build a backend for another library.

## Glyphs and pens

Each column holds a glyph and a pen.

- A **glyph** is what the column shows. Most characters are stored as their
  own UTF-8 bytes, so writing a glyph out is a single copy. A cluster of
  several characters, such as a flag or a letter with an accent mark, is kept
  once in the canvas, and the glyph refers to it.
- A **pen** is how the column looks: colors, attributes, and underline. A
  style with a hyperlink or an underline color is kept once in the canvas,
  and the pen refers to it.

Because each distinct glyph and pen has exactly one value, two columns look
the same exactly when their numbers are equal. That is what makes comparing
frames cheap.

```rust
use uncurses::color::Color;
use uncurses::raw::Canvas;
use uncurses::style::Style;

fn main() {
    let mut canvas = Canvas::new(40, 2);
    let green = canvas.pen(&Style::new().fg(Color::Green));
    canvas.put_str(0, 0, "hello", green);

    let mut out = Vec::new();
    canvas.render(&mut out);
    assert!(out.ends_with(b"\x1b[32mhello\x1b[m"));
}
```

## Two frames

A canvas keeps the frame you paint and the frame the terminal shows. Painting
notes which columns of each row it touched. `render` compares only those
columns with what is shown, and for each change writes the cheapest cursor
move, the pen change, and the glyphs, in one pass. Painting the same frame
again writes nothing.

Before that pass, the canvas looks for rows that moved together, as when a log
gains a line, and moves them with a scroll region instead of repainting them.
Blank stretches are erased rather than written, and rows that went blank at
the bottom are cleared with one erase.

## Where it fits

A canvas shares no state with `Screen` or `Program`. It writes into a
`Vec<u8>` you own and leaves the terminal's modes to you. The
[raw output guide]({{< relref "../guides/raw-output.md" >}}) shows how to set
one up, paint rows directly, and place the cursor. The Ratatui backend can draw
through a canvas too; see `UncursesBackend::set_canvas` in the
[API reference](/api/uncurses_ratatui/struct.UncursesBackend.html#method.set_canvas).
