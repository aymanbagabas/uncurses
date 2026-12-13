---
title: Asking the terminal
weight: 8
---

Terminals can report their colors, pixel size, current modes, and keyboard
features. The `request_*` methods on the backend send and flush their
requests. Replies arrive as events in the same loop as keys and mouse input.
Call the methods through `terminal.backend_mut()`, as
[Getting started]({{< relref "getting-started.md#reach-the-backend-through-the-ratatui-terminal" >}}) explains.

## Adapt to the terminal colors

This example asks for the default background color and the color scheme.
It shows each value when its reply arrives. Until then, it shows a fallback:

```rust
use std::io;

use uncurses::event::Event;
use uncurses_ratatui::DefaultTerminal;

fn run(terminal: &mut DefaultTerminal) -> io::Result<()> {
    let backend = terminal.backend_mut();
    backend.request_background_color()?;
    backend.request_color_scheme()?;

    let mut background = String::from("unknown");
    let mut scheme = String::from("unknown");

    loop {
        terminal.draw(|frame| {
            frame.render_widget(
                format!("Background: {background}\nColor scheme: {scheme}\nPress q to quit."),
                frame.area(),
            );
        })?;

        match terminal.backend_mut().read_event()? {
            Event::BackgroundColor(color) => background = color.to_hex(),
            Event::ColorScheme(value) => scheme = format!("{value:?}"),
            Event::KeyPress(key) if key.matches("q") => return Ok(()),
            _ => {}
        }
    }
}
```

The `ColorScheme` reply is `Dark` or `Light`. Use it to choose a theme.
If a terminal does not reply, the app still accepts input.

Use the reply event that matches each request:

| Request | Reply | An app can use it to |
| --- | --- | --- |
| `request_foreground_color()` | `ForegroundColor` | Pick text colors with enough contrast. |
| `request_background_color()` | `BackgroundColor` | Choose a light or dark theme. |
| `request_cursor_color()` | `CursorColor` | Draw a custom cursor in the same color. |
| `request_palette_color(index)` | `PaletteColor` | Match chart colors to the user's palette. |
| `request_cell_pixel_size()` | `CellPixelSize` | Size an image to a number of cells. |
| `request_window_pixel_size()` | `WindowPixelSize` | Convert pixel mouse positions to cells. |
| `request_cursor_position()` | `CursorPosition` | Find where output starts. See [Ratatui asks too](#ratatui-asks-too). |
| `request_cursor_style()` | `SettingReport` | Save the user's cursor shape before you change it. |
| `request_visibility()` | `Visibility` | Stop animations while the window is hidden. |
| `request_color_scheme()` | `ColorScheme` | Follow the system light or dark setting. |
| `request_kitty_keyboard()` | `KittyKeyboardEnhancements` | Find out if the terminal supports the Kitty keyboard protocol. See [Check the key protocol](#check-the-key-protocol). |
| `request_modify_other_keys()` | `ModifyOtherKeys` | Check the xterm key protocol. |

Replies do not have request IDs. Read the reply before sending another
request of the same kind. A timeout does not cancel a request, so a late
reply can still arrive.

## Check a mode

`request_mode` asks whether a terminal mode is recognized and whether it is
set. If setup needs the result before it can continue, wait with a deadline.
This helper returns `None` if no report arrives. It puts other events back
for the app to handle:

```rust
use std::io;
use std::time::{Duration, Instant};

use uncurses::ansi::mode::Mode;
use uncurses::event::Event;
use uncurses_ratatui::DefaultTerminal;

fn check_bracketed_paste(terminal: &mut DefaultTerminal) -> io::Result<Option<bool>> {
    let backend = terminal.backend_mut();
    backend.request_mode(Mode::BRACKETED_PASTE)?;

    let deadline = Instant::now() + Duration::from_millis(200);
    let mut pending = Vec::new();
    let result = (|| {
        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            if !backend.poll_event(Some(remaining))? {
                break;
            }
            match backend.try_read_event()? {
                Some(Event::ModeReport { mode: Mode::BRACKETED_PASTE, setting }) => {
                    return Ok(Some(setting.is_available()));
                }
                Some(event) => pending.push(event),
                None => {}
            }
        }
        Ok(None)
    })();
    for event in pending.into_iter().rev() {
        backend.unread_event(event);
    }
    result
}
```

Use `is_available()` to check if your app can use the reported mode.

## Check the key protocol

A terminal with the Kitty keyboard protocol replies to
`request_kitty_keyboard()` with its active flags. A terminal without the
protocol does not reply. Ask during setup, and set the flags when the reply
arrives. An app can then show its `Ctrl+I` shortcut, because the terminal
can tell it from `Tab`:

```rust
use std::io;

use uncurses::event::Event;
use uncurses_ratatui::{DefaultTerminal, KittyKeyboardFlags};

fn run(terminal: &mut DefaultTerminal) -> io::Result<()> {
    terminal.backend_mut().request_kitty_keyboard()?;
    let mut ctrl_i_works = false;
    loop {
        let help = if ctrl_i_works { "Ctrl+I: info, q: quit" } else { "q: quit" };
        terminal.draw(|frame| frame.render_widget(help, frame.area()))?;
        match terminal.backend_mut().read_event()? {
            Event::KittyKeyboardEnhancements(_) => {
                terminal
                    .backend_mut()
                    .set_kitty_keyboard(Some(KittyKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES))?;
                ctrl_i_works = true;
            }
            Event::KeyPress(key) if key.matches("q") => return Ok(()),
            _ => {}
        }
    }
}
```

Without a reply, `ctrl_i_works` stays `false` and the app keeps the older
key behavior. See [Better keys]({{< relref "terminal-features.md#better-keys" >}})
for the other flags.

## Ratatui asks too

Ratatui asks the backend for the cursor position in three cases:

- when you create a terminal with `Viewport::Inline`;
- when an inline viewport changes size during `draw`;
- in `Terminal::clear`, for every viewport.

The backend sends a cursor request and reads input for up to 100 ms. It keeps
other events in order for your app, then gives Ratatui the position. If no
reply arrives, Ratatui gets `(0, 0)`.

Cursor replies have no request ID. Most apps never request the cursor
position, so they need no extra code. An app that sends its own
`request_cursor_position()` must read that reply before Ratatui asks.
Otherwise, Ratatui takes the earlier reply as its own. Ratatui's reply then
arrives later as an ordinary event in your loop.

To find the cursor position yourself, call Ratatui's
`terminal.get_cursor_position()`. It waits up to 100 ms and reads its own
reply, so no request stays open in the usual case. A terminal that replies
later sends a `CursorPosition` event to your loop, and the next cursor query
can take that reply instead of its own:

```rust
use std::io;

use ratatui::layout::Position;
use uncurses_ratatui::DefaultTerminal;

fn cursor_start(terminal: &mut DefaultTerminal) -> io::Result<Position> {
    // Returns (0, 0) if the terminal does not reply within 100 ms.
    terminal.get_cursor_position()
}
```

The backend reads Ratatui's reply from the same input source as your loop.
In an async app, poll the event stream in the task that draws. See
[Draw and read in one task]({{< relref "async.md#draw-and-read-in-one-task" >}}).

Run `cargo run --example ratatui_inline` to watch an inline app request
the width and height of one cell in pixels.

## Related pages

- [Keys and events]({{< relref "events.md" >}}): build the loop that reads
  replies.
- [Terminal features]({{< relref "terminal-features.md" >}}): change the
  settings that these requests report.
