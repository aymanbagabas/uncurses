---
title: "Screen"
weight: 8
---

`Screen` connects a renderer, a pending byte queue, and a writer. It can own
or borrow each part. The writer can be a terminal, a `Vec<u8>`, a file, or
any other `Write` implementation. The renderer remembers what the terminal
shows between frames. [`Program`]({{< relref "program.md" >}}) manages the
interactive session.

## The parts

A screen is a [canvas and a renderer]({{< relref "canvas.md" >}}) with a
writer and a queue of bytes not yet written. It dereferences to the canvas,
so painting is direct, and forwards the renderer's settings.
`Screen::from_parts` assembles one from parts you made, such as a canvas over
your own arrays, and `into_parts` takes it apart again.

```mermaid
flowchart TB
  accTitle: The parts of a Screen
  accDescr {
    Program owns Screen in interactive applications.
    Screen joins a canvas and a renderer to a queue and a writer.
  }
  screen["Screen"] --> canvas["Canvas"]
  screen --> renderer["Renderer"]
  screen --> queue["Pending bytes"]
  screen --> writer["Terminal, file, or buffer"]
  program["Program"] -. owns for interactive apps .-> screen
```

After a short write the queue holds only what was not written, which may end
mid-sequence. The next `flush()` writes it first, and `into_parts` hands it
back so it can go out before anything else.

## Constructing one

`Screen::new(writer, size)` cannot fail and touches nothing. Hand it a writer you
already have. Opening a terminal belongs to the session, so it belongs to
[`Program`]({{< relref "program.md" >}}).

```rust
use uncurses::screen::Screen;
use uncurses::style::Style;
use uncurses::text::TextSurface;

fn main() -> std::io::Result<()> {
    let mut screen = Screen::new(Vec::new(), (20, 1));
    screen.set_str((0, 0), "hello", Style::default());
    screen.render()?;
    assert!(!screen.writer().is_empty());
    Ok(())
}
```

Drawing methods change the frame held in memory. `render()` compares it against
what is already on screen, sends only the differences, and flushes. Both
`render()` and `flush()` live on the screen, so an interactive app borrows it
from the program first.

## Drawing is a diff

```mermaid
flowchart TB
  accTitle: From a frame to output changes
  accDescr {
    The renderer compares the frame you paint with the tracked screen state.
    It sends only the resulting changes to the writer.
  }
  desired["The frame you painted"] --> diff["What actually changed"]
  tracked["What is already on screen"] --> diff
  diff --> bytes["Just those changes"]
  bytes --> writer["Sent to the writer"]
```

You can repaint the whole frame or just the rows you edit. The renderer
checks the touched cells and can print unchanged text when that costs fewer
bytes than moving the cursor past it.

The same drawing methods work on a buffer, a view, a text buffer, or the live
renderer, because they all share the same
[surface]({{< relref "surfaces.md" >}}) interface. `Screen` also accepts raw
bytes written straight to it, and keeps them in order with its own output.

## Inline or fullscreen

`Screen::new` starts inline, so it owns a band of rows in the normal terminal window,
positioned relative to wherever the cursor already sits, and everything above it
scrolls past as usual. Fullscreen means it owns the whole window instead. That
lines up with the alt screen, so in a terminal app switch it through
[`Program`]({{< relref "program.md" >}}), which moves the terminal and the
screen together.

<figure class="term-fig"><div class="term-windows"><div class="term-win"><div class="bar"><i></i><i></i><i></i><span>inline</span></div><div class="row">$ cargo build</div><div class="row">Compiling app v0.1.0</div><div class="row app">[####----] linking</div><div class="row app">3 of 8 crates done</div><div class="row">$ </div></div><div class="term-win"><div class="bar"><i></i><i></i><i></i><span>fullscreen</span></div><div class="row app">File  Edit  View</div><div class="row app">1  fn main() {</div><div class="row app">2      run();</div><div class="row app">3  }</div><div class="row app">~</div></div></div><figcaption>The highlighted rows are what the Screen owns. Inline draws a few live rows and hands them back, with everything else (like the build log) scrolling above; fullscreen draws over the whole window.</figcaption></figure>
