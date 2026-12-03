---
title: "Images and sized text"
weight: 11
---

A terminal can show content that cells alone cannot describe: a Kitty, Sixel,
or iTerm2 image, or a block of Kitty sized text. uncurses calls such content a
*region*. Your code owns the region and its escape bytes. The screen decides
when to write them.

This guide follows the [`regions` example](https://github.com/aymanbagabas/uncurses/blob/main/examples/examples/regions.rs).
The samples target the current source checkout.

## Implement a region

A region is a type that implements [`Region`](/api/uncurses/region/trait.Region.html).
It gives four answers:

- `id` identifies the region. Two regions on one screen need different IDs.
- `size` is the area in cells. A region placed again at a new size draws again.
- `draw` writes the payload at the top-left cell of the area.
- `clear` removes the payload from the terminal.

```rust
use std::io::{self, Write};

use uncurses::layout::{Position, Size};
use uncurses::region::{ClearContext, DrawContext, Region};

#[derive(Debug)]
struct Badge;

impl Region for Badge {
    fn id(&self) -> u64 {
        1
    }

    fn size(&self) -> Size {
        Size::new(4, 2)
    }

    fn draw(
        &self,
        out: &mut dyn Write,
        ctx: &DrawContext,
    ) -> io::Result<Option<Position>> {
        // Sized text cannot share its cells with other text.
        if !ctx.complete {
            return Ok(Some(ctx.origin));
        }
        // Kitty sized text: "OK" at twice the normal size.
        out.write_all(b"\x1b7")?;
        out.write_all(b"\x1b]66;s=2:w=2;OK\x1b\\")?;
        out.write_all(b"\x1b8")?;
        Ok(Some(ctx.origin))
    }

    fn clear(
        &self,
        out: &mut dyn Write,
        ctx: &ClearContext,
    ) -> io::Result<Option<Position>> {
        // An erase at the top-left cell removes the whole block. Away from
        // that cell, the erase would remove other text.
        if ctx.at_origin {
            out.write_all(b"\x1b[X")?;
        }
        Ok(ctx.cursor)
    }
}

fn main() {}
```

## Place it on the screen

Call [`place`](/api/uncurses/buffer/trait.SurfaceMut.html#method.place) with
the top-left cell and the region. Each cell of the area then holds the region.
Place the region again on each frame that you draw from scratch, the same way
that you write text again.

This fragment continues the first sample:

```rust
use std::sync::Arc;

use uncurses::buffer::SurfaceMut;
use uncurses::layout::Position;
use uncurses::screen::Screen;

let badge = Arc::new(Badge);
let mut screen = Screen::new(Vec::new(), (20, 4));
screen.place(Position::new(2, 1), badge.clone());
screen.render()?;
```

## When the screen writes the payload

`render` calls `draw` when the region appears, moves, or changes size. It also
calls `draw` when text covers part of the region or leaves it, and when a
region that overlaps it redraws or leaves. Text that changes over other text
in the area writes no payload. Overlapping regions draw from the bottom up.

`render` calls `clear` before each later `draw` and when a region leaves the
screen, so each `draw` starts from a terminal without the old copy. A frame
that erases the whole screen skips `clear`.
[`ClearContext`](/api/uncurses/region/struct.ClearContext.html) tells `clear`
whether the cursor is at the old top-left cell. After the screen shrinks, that
cell can be outside the screen. The `Badge` sample erases only at that cell.

Text that you write over an image appears on top of it. The screen writes that
text after the payload. [`DrawContext`](/api/uncurses/region/struct.DrawContext.html)
tells `draw` whether every cell of the area holds the region, and whether the
frame erased the whole screen first. Kitty sized text cannot share its cells,
so the `Badge` sample draws nothing while text covers part of it.

When `draw` or `clear` returns an error, the screen drops the bytes of that
call and shows blanks in the area. The frame completes, and `render` returns
the error. After a `clear` error, the old payload can stay on the screen. The
next `render` calls `clear` again, and the region draws after that call
succeeds. After a `draw` error, the next `render` calls `draw` again. These
retries happen even when no cell changes.

## Rules for the payload

The renderer moves the cursor to the region origin before `draw`. Each
callback owns its cursor behavior and reports the final position. A callback
can save and restore the cursor inside its payload. It can return `None` when
the final position is unknown or has pending wrap. The renderer re-anchors
before its next move. Each callback must leave the pen at its default state
and close any hyperlink that it opens. Keep these rules in the payload:

- Do not scroll the screen. Keep a Sixel image above the last row.
- Keep the payload inside the area that `size` reports.
- Write a Kitty image below the text with `C=1` and a `z` index below
  `-1073741824`.

The screen draws a region only when its top-left cell is on the screen and its
whole area fits. Otherwise the cells of the region show as blanks. Clip or crop
the region to the visible area before you place it.

While a region is on the screen, the renderer redraws rows instead of
scrolling them.
