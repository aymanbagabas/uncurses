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

## Switch screens while the app runs

An app can go back to the main screen to show output, then return to the alt
screen. After each switch, call `terminal.clear()`. Each screen holds
different text, so Ratatui must draw the next frame in full.

```rust
use std::io;

use uncurses::event::{Event, KeyCode};
use uncurses_ratatui::DefaultTerminal;

fn run(terminal: &mut DefaultTerminal) -> io::Result<()> {
    let mut on_alt_screen = true;
    loop {
        let title = if on_alt_screen { "Alt screen" } else { "Main screen" };
        terminal.draw(|frame| frame.render_widget(title, frame.area()))?;

        let backend = terminal.backend_mut();
        let Event::KeyPress(key) = backend.read_event()? else { continue };
        match key.code {
            KeyCode::Char('q') => return Ok(()),
            KeyCode::Char('s') => {
                if on_alt_screen {
                    backend.leave_alt_screen()?;
                } else {
                    backend.enter_alt_screen()?;
                }
                on_alt_screen = !on_alt_screen;
                terminal.clear()?;
            }
            _ => {}
        }
    }
}
```

The backend keeps a separate cursor state and keyboard state for each screen,
and it sets them again after each switch. See the `ratatui_alt_screen`
example for a complete program.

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
