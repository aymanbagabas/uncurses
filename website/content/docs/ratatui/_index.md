---
title: Ratatui
weight: 4
aliases:
  - /docs/guides/ratatui-backend/
sidebar:
  open: true
---

[Ratatui](https://ratatui.rs) is a popular Rust library for building terminal
apps out of widgets: lists, tables, charts, popups, and more. The
`uncurses-ratatui` crate lets those widgets draw through uncurses. You keep
writing Ratatui code, and uncurses handles the terminal: keys, the mouse,
paste, colors, window titles, and putting everything back when your app exits.

The samples in this section target the current checkout.

## What you get

- **Fast drawing.** Ratatui decides what changed. The backend writes only those
  cells, in as few bytes as it can.
- **Rich input.** Keys with every modifier, key releases, mouse clicks and
  drags, the scroll wheel, pasted text, and focus changes all arrive as one
  `Event` type.
- **Terminal features in one call.** Set the window title, the cursor shape,
  the clipboard, a progress bar in the tab, or the terminal colors.
- **Clean exits.** The backend remembers every change it makes. One call to
  `restore` undoes all of them, and the backend also cleans up if your app
  returns early or panics.
- **Pause and suspend.** Hand the terminal to an editor or a shell, or stop on
  `Ctrl+Z`, then come back exactly where you were.

## A first look

This program shows a box, waits for a key, and exits cleanly:

```rust
use std::io;

use ratatui::widgets::{Block, Paragraph};
use uncurses::event::Event;
use uncurses_ratatui::UncursesBackend;

fn main() -> io::Result<()> {
    let mut backend = UncursesBackend::stdio()?;
    backend.init()?;
    backend.enter_alt_screen()?;
    let mut terminal = ratatui::Terminal::new(backend)?;

    let result = (|| loop {
        terminal.draw(|frame| {
            let hello = Paragraph::new("Hello! Press any key to quit.")
                .block(Block::bordered().title("uncurses + Ratatui"));
            frame.render_widget(hello, frame.area());
        })?;
        if let Event::KeyPress(_) = terminal.backend_mut().read_event()? {
            return Ok(());
        }
    })();

    let restore = terminal.backend_mut().restore();
    result.and(restore)
}
```

[Getting started]({{< relref "getting-started.md#three-types-work-together" >}})
explains each type in this program. Run `cargo run --example ratatui_minimal`
in the repository to see a complete
program, or browse the other `ratatui_*`
[examples](https://github.com/aymanbagabas/uncurses/tree/main/examples/examples).

## Pick a topic

{{< cards >}}
  {{< card link="getting-started" title="Getting started" subtitle="Install the crate, connect to a terminal, and exit cleanly." >}}
  {{< card link="fullscreen-and-inline" title="Fullscreen and inline" subtitle="Take over the screen, or draw a few lines below your prompt." >}}
  {{< card link="events" title="Keys and events" subtitle="Read keys, paste, focus, and resizes, with or without a timer." >}}
  {{< card link="mouse" title="Mouse" subtitle="Clicks, drags, hover, and the scroll wheel." >}}
  {{< card link="cursor" title="The cursor" subtitle="Show it, move it, and change its shape and color." >}}
  {{< card link="async" title="Async apps" subtitle="Read events as a stream inside a Tokio loop." >}}
  {{< card link="terminal-features" title="Terminal features" subtitle="Titles, clipboard, progress, colors, and better keys." >}}
  {{< card link="asking-the-terminal" title="Asking the terminal" subtitle="Find out the colors, the size in pixels, and what the terminal supports." >}}
  {{< card link="pause-and-suspend" title="Pause, resume, and suspend" subtitle="Open an editor, stop on Ctrl+Z, and come back." >}}
{{< /cards >}}
