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
    assert!(out.ends_with(b"\x1b[32mhello"));

    // Hand the terminal back with the default pen.
    out.clear();
    canvas.reset_pen(&mut out);
    assert_eq!(out, b"\x1b[m");
}
```

A blank keeps only what it shows: its background, an underline, and a
strikethrough. A space painted bold red on blue is stored as a blank on blue,
so it compares equal to any other blank on blue, and the canvas can draw it
with whatever foreground the terminal has at the time. In the same way, a pen
is stored as the color profile draws it: on a 256-color terminal, two shades
of red that map to the same palette entry are the same pen, and changing one
into the other writes nothing.

## Two frames

A canvas keeps the frame you paint and a model of the terminal: what every
column shows, where the cursor is, including a cursor waiting to wrap at the
end of a row, and which pen the terminal draws with. Painting notes which
columns of each row it touched. `render` compares only those columns with what
is shown, and every byte it writes goes through an operation of the model, so
the model always matches the terminal.

Each change is priced by the bytes it takes, from the lengths of the
sequences themselves, and the cheapest form wins:

- The cursor moves by whichever is shortest: an absolute move, a carriage
  return and line feeds, a relative move, a backspace, a reverse index, a
  column or row address, or, when the terminal keeps its default tab stops,
  tabs.
- Rows that moved together, as when a log gains a line, are moved with line
  inserts and deletes or a scroll region instead of being repainted.
- A row whose text shifted sideways, as when you type into the middle of a
  line, is shifted with character inserts or deletes, and only what still
  differs is drawn.
- A repeated character is written once and repeated; blank stretches are
  erased; rows that went blank at the bottom are cleared with one erase.
- The pen changes by the shortest set of attribute and color changes, or by a
  reset when that is shorter.

The pen and the cursor carry over from one render to the next, so a frame
that changes one styled cell writes just that cell. Painting the same frame
again writes nothing.

## Handing the terminal back

Since the terminal keeps the pen the last render used, write
`reset_pen` before anything else writes to the terminal, such as when your
program exits or prints below the canvas. If something else did write to the
terminal, call `forget_pen` and `forget_cursor`, so the next render sets both
again rather than trusting what it last wrote.

## Where it fits

A canvas shares no state with `Screen` or `Program`. It writes into a
`Vec<u8>` you own and leaves the terminal's modes to you. The
[raw output guide]({{< relref "../guides/raw-output.md" >}}) shows how to set
one up, paint rows directly, and place the cursor. The Ratatui backend can draw
through a canvas too; see `UncursesBackend::set_canvas` in the
[API reference](/api/uncurses_ratatui/struct.UncursesBackend.html#method.set_canvas).
