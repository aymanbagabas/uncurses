---
title: Asking the terminal
weight: 8
---

Terminals can report their colors, pixel size, current modes, and keyboard
features. The backend sends requests. Your app reads the matching reply
events and decides what to do with them.

## Request one value

This example asks for the default background color and the color scheme.
It reads events until both replies arrive or the deadline passes:

```rust
use std::io::{self, Write};
use std::time::{Duration, Instant};

use uncurses::event::Event;
use uncurses_ratatui::DefaultTerminal;

fn read_appearance(terminal: &mut DefaultTerminal) -> io::Result<()> {
    let backend = terminal.backend_mut();
    backend.request_background_color()?;
    backend.request_color_scheme()?;
    backend.flush()?;

    let deadline = Instant::now() + Duration::from_millis(200);
    let mut got_background = false;
    let mut got_scheme = false;

    while !(got_background && got_scheme) {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        if !backend.poll_event(Some(remaining))? {
            break;
        }
        while let Some(event) = backend.try_read_event()? {
            match event {
                Event::BackgroundColor(color) => {
                    got_background = true;
                    println!("Background: {color:?}");
                }
                Event::ColorScheme(scheme) => {
                    got_scheme = true;
                    println!("Color scheme: {scheme:?}");
                }
                _ => {}
            }
        }
    }
    Ok(())
}
```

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
set. Check `is_available()` before you depend on the result:

```rust
use std::io::{self, Write};
use std::time::Duration;

use uncurses::ansi::mode::Mode;
use uncurses::event::Event;
use uncurses_ratatui::DefaultTerminal;

fn check_bracketed_paste(terminal: &mut DefaultTerminal) -> io::Result<()> {
    let backend = terminal.backend_mut();
    backend.request_mode(Mode::BRACKETED_PASTE)?;
    backend.flush()?;

    if backend.poll_event(Some(Duration::from_millis(200)))? {
        while let Some(event) = backend.try_read_event()? {
            if let Event::ModeReport { mode, setting } = event {
                if mode == Mode::BRACKETED_PASTE {
                    println!("Supported: {}", setting.is_available());
                }
            }
        }
    }
    Ok(())
}
```

## Ask for a group of features

`Probe` groups common capability requests. It captures the terminal
environment and returns a record that your app owns:

```rust
use std::io::{self, Write};
use std::time::{Duration, Instant};

use uncurses::event::Event;
use uncurses_ratatui::Probe;

fn query_capabilities(terminal: &mut uncurses_ratatui::DefaultTerminal) -> io::Result<()> {
    let backend = terminal.backend_mut();
    let mut probe = Probe::new(backend.terminal().env());
    probe.background_color = true;
    probe.kitty_keyboard = true;
    let mut capabilities = probe.query_capabilities(backend, true)?;
    backend.flush()?;

    let deadline = Instant::now() + Duration::from_millis(300);
    let mut got_da1 = false;
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        if !backend.poll_event(Some(remaining))? {
            break;
        }
        while let Some(event) = backend.try_read_event()? {
            got_da1 |= matches!(event, Event::PrimaryDeviceAttributes(_));
            capabilities.record(&event);
            if got_da1
                && capabilities.background_color().is_some()
                && capabilities.kitty_keyboard().is_some()
            {
                break;
            }
        }
        if got_da1
            && capabilities.background_color().is_some()
            && capabilities.kitty_keyboard().is_some()
        {
            break;
        }
    }
    println!("Terminal name: {:?}", capabilities.terminal_name());
    println!("Background: {:?}", capabilities.background_color());
    println!("Keyboard: {:?}", capabilities.kitty_keyboard());
    if !got_da1 {
        println!("The terminal did not send its DA1 reply before the deadline.");
    }
    Ok(())
}
```

The app owns the deadline. It can also pass replies to `capabilities.record`
after the deadline, if those events arrive later.

The `ColorScheme` reply is `Dark` or `Light`. It gives your app a hint for
choosing a matching theme.

## Ratatui asks too

Ratatui asks for cursor position when it creates an inline terminal and
after some resizes. Read replies to your own cursor-position requests before
the next `draw`. A cursor reply has no request ID, so an earlier unanswered
request can be mistaken for Ratatui's reply. Avoid `Probe`'s cursor-based
width measurement during inline setup.

See the `ratatui_inline` example for a full query flow.
