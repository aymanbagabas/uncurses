---
title: Fullscreen and inline
weight: 2
---

A terminal app can take over the whole window, or it can draw a few lines
below the shell prompt and leave the rest of the terminal alone. The backend
supports both styles. An app can also
[switch between them](#switch-between-inline-and-fullscreen) while it runs.

## Fullscreen apps

Most terminals have two screens. The *main screen* holds your shell and its
history. The *alt screen* is a blank, separate page with no scrollback. Full
screen apps such as editors and file managers draw on the alt screen, so the
shell history comes back unchanged when they exit.

Call `enter_alt_screen()` before you build the Ratatui terminal:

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
            let block = Block::bordered().title("Fullscreen");
            frame.render_widget(Paragraph::new("Press any key").block(block), frame.area());
        })?;
        if let Event::KeyPress(_) = terminal.backend_mut().read_event()? {
            return Ok(());
        }
    })();

    // `restore` also leaves the alt screen.
    let restore = terminal.backend_mut().restore();
    result.and(restore)
}
```

Ratatui fills the whole window and follows the window size when the user
resizes it.

## Inline apps

An inline app draws in a small area, called the *viewport*, below the shell
prompt. The shell history stays visible above it. This style suits progress
bars, prompts, pickers, and status panels.

Stay on the main screen, and give Ratatui an inline viewport with the number
of lines to use:

```rust
use std::io;
use std::time::Duration;

use ratatui::text::Line;
use ratatui::widgets::{Gauge, Widget};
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
                Line::from(format!("downloaded part {step}")).render(buffer.area, buffer);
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

## Switch between inline and fullscreen

Most apps choose one view. Some apps change views while they run. For
example, a picker can start below the shell prompt, then expand to fill the
window. Press `a` in this example to switch between a three-line panel and
fullscreen. Press `q` to quit from either view.

The inline view uses the main screen, and the fullscreen view uses the alt
screen:

```rust
use std::io;

use ratatui::widgets::{Block, Paragraph};
use ratatui::{Frame, Terminal, TerminalOptions, Viewport};
use uncurses::event::Event;
use uncurses::terminal::{Stdin, Stdout};
use uncurses_ratatui::UncursesBackend;

type Backend = UncursesBackend<Stdin, Stdout>;

fn main() -> io::Result<()> {
    let mut backend = UncursesBackend::stdio()?;
    backend.init()?;
    let result = run(&mut backend);
    backend.restore().and(result)
}

fn run(backend: &mut Backend) -> io::Result<()> {
    let mut fullscreen = false;
    loop {
        let (name, viewport) = match fullscreen {
            true => ("Fullscreen", Viewport::Fullscreen),
            false => ("Inline", Viewport::Inline(3)),
        };
        // This Ratatui terminal borrows the backend until the view ends.
        let mut terminal = Terminal::with_options(&mut *backend, TerminalOptions { viewport })?;
        if !show_view(&mut terminal, name)? {
            return Ok(());
        }
        if fullscreen {
            terminal.backend_mut().leave_alt_screen()?;
        } else {
            // Remove the inline panel before the main screen returns later.
            let origin = terminal.get_frame().area().as_position();
            terminal.clear()?;
            terminal.set_cursor_position(origin)?;
            terminal.backend_mut().enter_alt_screen()?;
        }
        fullscreen = !fullscreen;
    }
}

/// Draw one view until the user presses `a` (returns `true`) or `q`.
fn show_view(terminal: &mut Terminal<&mut Backend>, name: &str) -> io::Result<bool> {
    loop {
        terminal.draw(|frame| draw(frame, name))?;
        if let Event::KeyPress(key) = terminal.backend_mut().read_event()? {
            if key.matches("q") {
                return Ok(false);
            }
            if key.matches("a") && !key.repeat {
                return Ok(true);
            }
        }
    }
}

fn draw(frame: &mut Frame, name: &str) {
    let area = frame.area();
    let title = format!("{name} ({}x{})", area.width, area.height);
    let text = Paragraph::new("Press 'a' to switch views, 'q' to quit");
    frame.render_widget(text.block(Block::bordered().title(title)), area);
}
```

A Ratatui `Terminal` keeps the viewport that you give it at creation, and you
cannot change that viewport later. To switch views, `run` creates a new
`Terminal` that borrows the same backend. The backend stays active, so raw
mode, terminal modes, and unread input continue across the switch. Keep
application data outside the loop so it also continues.

Before each expansion, the example clears the inline panel and returns the
cursor to its start. `leave_alt_screen()` returns to that position on the
main screen. The new inline panel starts there, with the shell history above
it. `restore()` gives the terminal back to the shell when the app exits.

Run the complete example with `cargo run -p examples --example ratatui_alt_screen`.
