---
title: "Canvas and renderer"
weight: 11
---

Drawing has two halves. A **canvas** holds what you want on screen: a glyph
and a pen for every cell. A **renderer** holds what it knows about the
terminal, and turns a canvas into the bytes that make the terminal show it.
A [screen]({{< relref "screen.md" >}}) puts one of each together with a
writer. These examples target the current source.

## Glyphs and pens

Each cell holds a glyph and a pen.

- A **glyph** is what the cell shows. Most characters are stored as their own
  UTF-8 bytes, so writing a glyph out is a single copy. A cluster of several
  characters, such as a flag or a letter with an accent mark, is kept once in
  the canvas, and the glyph refers to it.
- A **pen** is how the cell looks: colors, attributes, and underline. A style
  with a hyperlink or an underline color is kept once in the canvas, and the
  pen refers to it.

Equal cells are equal numbers, so finding what changed is integer comparison.
You can also draw with `TextSurface`, or edit one cell with `cell_mut`, whose
guard writes back when it is dropped.

```rust
use uncurses::color::Color;
use uncurses::renderer::{Canvas, Renderer};
use uncurses::style::Style;

fn main() {
    let mut canvas = Canvas::new(40, 2);
    let mut renderer = Renderer::new();
    let green = canvas.pen(&Style::new().fg(Color::Green));
    canvas.put_str(0, 0, "hello", green);

    let mut out = Vec::new();
    renderer.render(&mut canvas, &mut out);
    assert!(out.ends_with(b"\x1b[32mhello"));

    // Hand the terminal back with the default pen.
    out.clear();
    renderer.reset_pen(&mut out);
    assert_eq!(out, b"\x1b[m");
}
```

A blank keeps only what it shows: its background, an underline, and a
strikethrough. A space painted bold red on blue is stored as a blank on blue,
so it equals every other blank on blue. The canvas keeps the colors you
painted; the renderer reduces them for the terminal on the way out, so a late
truecolor reply brings the full colors back without another paint.

## What the renderer knows

The renderer remembers where the cursor is, which pen the terminal draws
with, and, with `History::Retained`, what every cell shows. It compares the
canvas with that image and writes the cheapest bytes that make them agree:

- The cursor moves by whichever is shortest: an absolute move, a carriage
  return and line feeds, a relative move, a backspace, a column or row
  address, or tab stops.
- Rows that moved together scroll into place with line inserts and deletes,
  a scroll region, or line feeds and reverse indexes at the screen's edges.
  A scroll that leaves rows to repair is used only when frames are presented
  at once.
- A row whose text shifted sideways, as when you type into the middle of a
  line, shifts with character inserts or deletes, and only what still
  differs is drawn.
- A repeated character is written once and repeated, blank stretches are
  erased, and rows that went blank at the bottom are cleared with one erase.
- The pen changes by the shortest set of attribute and color changes, or by a
  reset when that is shorter.

The pen and the cursor carry over between frames, so a frame that changes one
styled cell writes just that cell, and painting the same frame again writes
nothing.

A renderer places frames in one of three ways. `Placement::Fullscreen` owns
the whole screen, as on the alt screen. `Placement::Inline` draws a band of
rows below the scrollback, addressed relative to the cursor, so the shell's
history survives. `Placement::Shared` draws only the cells you paint on a
screen that other output also uses.

## Choosing a memory budget

A glyph uses four bytes and a pen uses eight. Each row has a four-byte damage
record that says which columns were painted since the last frame.
`Canvas::from_planes` uses arrays you own, borrowed or moved in, and
`Canvas::try_from_storage` also takes the damage records. `into_storage` gives
all three back.

`History::Retained` keeps an image of the screen, twelve bytes a cell, which
lets the renderer compare, skip unchanged stretches, and plan scrolls.
`History::Damage` keeps none: what you painted is the update. Painting text
over what a row already holds still skips the parts that stay the same. Use
the `frame_storage` example to try fixed-size storage.

## Handing the terminal back

The terminal keeps the pen the last frame used, so call `reset_pen` before
anything else writes to it, such as when your program exits. If something
else did write to the terminal, call `forget_pen` and
`invalidate_tracked_cursor`, or `invalidate` to draw everything again.

## Painting in parallel

`rows_mut` lends whole rows with their damage records, and `split_at` divides
them between exclusive borrows, so scoped threads can paint disjoint bands
without a lock. The borrow ends before the canvas can be rendered. A producer
can also paint a second pair of arrays while the first renders, then trade
them with `swap_planes`. Make interned pens and glyphs before lending rows,
and after `compact` make again any handle held outside the canvas.

See the [raw output guide]({{< relref "../guides/raw-output.md" >}}) for
painting rows and placing the cursor.
