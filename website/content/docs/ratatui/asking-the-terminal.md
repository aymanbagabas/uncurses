---
title: Asking the terminal
weight: 8
---

Terminals can report their colors, pixel size, current modes, and keyboard
features. The `request_*` methods send and flush their requests. Replies
arrive as events in the same loop as keys and mouse input.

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

| Request | Reply |
| --- | --- |
| `request_foreground_color()` | `ForegroundColor` |
| `request_background_color()` | `BackgroundColor` |
| `request_cursor_color()` | `CursorColor` |
| `request_palette_color(index)` | `PaletteColor` |
| `request_cell_pixel_size()` | `CellPixelSize` |
| `request_window_pixel_size()` | `WindowPixelSize` |
| `request_cursor_style()` | `SettingReport` |
| `request_visibility()` | `Visibility` |
| `request_color_scheme()` | `ColorScheme` |
| `request_kitty_keyboard()` | `KittyKeyboardEnhancements` |
| `request_modify_other_keys()` | `ModifyOtherKeys` |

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

## Ratatui asks too

Ratatui asks for cursor position when it creates an inline terminal and
after some resizes. Read replies to your own cursor-position requests before
the next `draw`. A cursor reply has no request ID, so an earlier unanswered
request can be mistaken for Ratatui's reply.

Run `cargo run --example ratatui_inline` to watch an inline app request
the width and height of one cell in pixels.
