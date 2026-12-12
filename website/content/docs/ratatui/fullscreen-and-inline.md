---
title: Fullscreen and inline
weight: 2
---

A terminal app can take over the whole window, or it can draw a few lines
below the shell prompt and leave the rest of the terminal alone. The backend
supports both styles, and an app can switch between screens while it runs.

## Fullscreen apps

Most terminals have two screens. The *main screen* holds your shell and its
history. The *alt screen* is a blank, separate page with no scrollback. Full
screen apps such as editors and file managers draw on the alt screen, so the
shell history comes back unchanged when they exit.

Call `enter_alt_screen()` before you build the Ratatui terminal:

```rust
use std::io;

use ratatui::widgets::{Block, Paragraph};
use uncurses_ratatui::UncursesBackend;

fn main() -> io::Result<()> {
    let mut backend = UncursesBackend::stdio()?;
    backend.init()?;
    backend.enter_alt_screen()?;
    let mut terminal = ratatui::Terminal::new(backend)?;

    let result = (|| {
        terminal.draw(|frame| {
            let block = Block::bordered().title("Fullscreen");
            frame.render_widget(Paragraph::new("Press any key").block(block), frame.area());
        })?;
        terminal.backend_mut().read_event()?;
        Ok(())
    })();

    // `restore` also leaves the alt screen.
    let restore = terminal.backend_mut().restore();
    result.and(restore)
}
```

Ratatui fills the whole window and follows the window size when the user
resizes it.

## Switch between inline and fullscreen

A picker can start below the shell prompt, then expand to fill the window.
Press `a` in this example to switch between a three-line panel and fullscreen.
Press `q` to quit from either view.

Each switch changes both the screen and the Ratatui viewport. The inline
view uses the main screen. The fullscreen view uses the alt screen.

```rust
use std::io;

use ratatui::widgets::{Block, Paragraph};
use ratatui::{TerminalOptions, Viewport};
use uncurses::event::Event;
use uncurses_ratatui::{DefaultTerminal, UncursesBackend};

fn main() -> io::Result<()> {
    let mut backend = UncursesBackend::stdio()?;
    backend.init()?;
    let mut fullscreen = false;
    loop {
        let viewport = if fullscreen {
            Viewport::Fullscreen
        } else {
            Viewport::Inline(3)
        };
        let mut terminal = ratatui::Terminal::with_options(backend, TerminalOptions { viewport })?;
        let result = run(&mut terminal, fullscreen);
        if !matches!(result, Ok(true)) {
            let restore = terminal.backend_mut().restore();
            return result.map(|_| ()).and(restore);
        }

        // Let Ratatui finish cursor cleanup before it drops the placeholder.
        terminal.show_cursor()?;
        backend = std::mem::replace(terminal.backend_mut(), UncursesBackend::stdio()?);
        if fullscreen {
            backend.leave_alt_screen()?;
        } else {
            backend.enter_alt_screen()?;
        }
        fullscreen = !fullscreen;
    }
}

fn run(terminal: &mut DefaultTerminal, fullscreen: bool) -> io::Result<bool> {
    loop {
        terminal.draw(|frame| {
            let area = frame.area();
            let view = if fullscreen { "Fullscreen" } else { "Inline" };
            let title = format!("{view} ({}x{})", area.width, area.height);
            frame.render_widget(
                Paragraph::new("Press 'a' to switch views, 'q' to quit")
                    .block(Block::bordered().title(title)),
                area,
            );
        })?;
        let Event::KeyPress(key) = terminal.backend_mut().read_event()? else {
            continue;
        };
        if key.matches("q") {
            return Ok(false);
        }
        if key.matches("a") && !key.repeat {
            if !fullscreen {
                let origin = terminal.get_frame().area().as_position();
                terminal.clear()?;
                terminal.set_cursor_position(origin)?;
            }
            return Ok(true);
        }
    }
}
```

Ratatui sets the viewport when you create its `Terminal`. On each switch,
the example moves the active backend to a new `Terminal`. An inactive backend
takes its place in the old `Terminal`. The active backend keeps raw mode
and preserves unread input. Keep application data outside the loop so it
survives each switch.

Before each expansion, the example clears the inline panel and returns the
cursor to its start. `leave_alt_screen()` returns to that position on the
main screen. The new inline panel starts there, with the shell history above
it. `restore()` gives the terminal back to the shell when the app exits.

Run the complete example with `cargo run -p examples --example ratatui_alt_screen`.

## Inline apps

An inline app draws in a small area, called the *viewport*, below the shell
prompt. The shell history stays visible above it. This style suits progress
bars, prompts, pickers, and status panels.

Stay on the main screen, and give Ratatui an inline viewport with the number
of lines to use:

```rust
use std::io;
use std::time::Duration;

use ratatui::widgets::{Gauge, Paragraph, Widget};
use ratatui::{TerminalOptions, Viewport};
use uncurses_ratatui::UncursesBackend;

fn main() -> io::Result<()> {
    let mut backend = UncursesBackend::stdio()?;
    backend.init()?;
    let mut terminal = ratatui::Terminal::with_options(
        backend,
        TerminalOptions {
            viewport: Viewport::Inline(1),
        },
    )?;

    let result = (|| {
        for step in 1..=10u16 {
            // Print a line above the viewport. It stays in the scrollback.
            terminal.insert_before(1, |buffer| {
                Paragraph::new(format!("downloaded part {step}")).render(buffer.area, buffer);
            })?;
            terminal.draw(|frame| {
                frame.render_widget(Gauge::default().percent(step * 10), frame.area());
            })?;
            // Wait, but also wake up when the user presses a key.
            if terminal.backend_mut().poll_event(Some(Duration::from_millis(200)))? {
                break;
            }
        }
        Ok(())
    })();

    let restore = terminal.backend_mut().restore();
    result.and(restore)
}
```

`insert_before` adds lines above the viewport. Those lines scroll up into
the shell history, like normal program output. The last frame stays on the
screen when the app exits.

{{< callout type="info" >}}
To place an inline viewport, Ratatui asks the terminal where the cursor is.
If your app also sends questions to the terminal, read the replies before
the next `draw`. See [Asking the terminal]({{< relref "asking-the-terminal.md#ratatui-asks-too" >}}).
{{< /callout >}}

## A fixed area

`Viewport::Fixed(rect)` draws in one rectangle of the screen and leaves the
rest alone. Ratatui does not move or resize a fixed viewport.

```rust
use std::io;

use ratatui::layout::Rect;
use ratatui::{TerminalOptions, Viewport};
use uncurses_ratatui::UncursesBackend;

fn main() -> io::Result<()> {
    let mut backend = UncursesBackend::stdio()?;
    backend.init()?;
    let mut terminal = ratatui::Terminal::with_options(
        backend,
        TerminalOptions {
            viewport: Viewport::Fixed(Rect::new(0, 0, 30, 3)),
        },
    )?;
    let result = (|| {
        terminal.draw(|frame| frame.render_widget("Top-left corner", frame.area()))?;
        Ok(())
    })();
    let restore = terminal.backend_mut().restore();
    result.and(restore).map(|_| ())
}
```

## Which one to choose

| Your app | Use |
| --- | --- |
| Takes over the window, like an editor or a dashboard | `enter_alt_screen()` and the default viewport |
| Shows progress or a prompt, then gives the shell back | `Viewport::Inline(lines)` |
| Draws in one known part of the screen | `Viewport::Fixed(rect)` |

To learn more about how inline drawing works, read the core
[inline rendering guide]({{< relref "../guides/inline-rendering.md" >}}).
