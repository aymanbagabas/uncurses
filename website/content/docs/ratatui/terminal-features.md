---
title: Terminal features
weight: 7
---

The backend gives your app direct access to terminal features such as window
titles, clipboard data, colors, and enhanced key reports. Turn on only the
features that your app uses. `restore()` resets every mode and setting the
backend recorded.

## Titles, clipboard, and progress

Set a title for the terminal tab or window. An empty title resets it:

```rust
use std::io;

use uncurses_ratatui::DefaultTerminal;

fn set_titles(terminal: &mut DefaultTerminal) -> io::Result<()> {
    let backend = terminal.backend_mut();
    backend.set_title("Build monitor")?;
    backend.set_window_title("Build monitor")?;
    backend.set_icon_title("Build")?;
    backend.set_title("")?;
    Ok(())
}
```

Copy bytes to the system clipboard or the primary selection:

```rust
use std::io;

use uncurses_ratatui::DefaultTerminal;

fn copy_text(terminal: &mut DefaultTerminal) -> io::Result<()> {
    let backend = terminal.backend_mut();
    backend.set_system_clipboard(b"copied text")?;
    backend.set_primary_clipboard(b"selected text")
}
```

Clipboard access depends on terminal support and its security policy. To
read clipboard data, call `request_system_clipboard()` or
`request_primary_clipboard()`, then handle `ClipboardStart`,
`ClipboardChunk`, and `ClipboardEnd` events.

Show progress in terminal chrome when the terminal supports it:

```rust
use std::io;

use uncurses_ratatui::DefaultTerminal;
use uncurses_ratatui::ProgressState;

fn show_progress(terminal: &mut DefaultTerminal) -> io::Result<()> {
    let backend = terminal.backend_mut();
    backend.set_progress_state(ProgressState::Normal(45))?;
    backend.beep()?;
    backend.reset_progress_state()
}
```

## Colors

Use `Color::rgb` to set the default foreground, background, or cursor color.
Use `set_palette_color` to change one indexed color:

```rust
use std::io;

use uncurses_ratatui::DefaultTerminal;
use uncurses::color::Color;

fn set_colors(terminal: &mut DefaultTerminal) -> io::Result<()> {
    let backend = terminal.backend_mut();
    backend.set_foreground_color(Color::rgb(230, 230, 230))?;
    backend.set_background_color(Color::rgb(24, 28, 38))?;
    backend.set_cursor_color(Color::rgb(255, 190, 80))?;
    backend.set_palette_color(4, Color::rgb(90, 150, 255))?;

    backend.reset_foreground_color()?;
    backend.reset_background_color()?;
    backend.reset_cursor_color()?;
    backend.reset_palette_colors()
}
```

The terminal can choose whether to apply a color change. Use
[Asking the terminal]({{< relref "asking-the-terminal.md" >}}) to query
the colors it reports.

## Window and focus reports

Enable these modes when your app uses the related events:

| Method | Event |
| --- | --- |
| `enable_focus_events()` | `FocusIn` and `FocusOut` |
| `enable_color_scheme_updates()` | `ColorScheme` |
| `enable_visibility_reports()` | `Visibility` |
| `enable_in_band_resize()` after a support check | Resize reports inside the input stream |

Before you enable in-band resize, call `request_mode(Mode::IN_BAND_RESIZE)`.
Enable it only if the matching `ModeReport` returns `true` from
`setting.is_available()`. On Unix, in-band reports replace resize signals.
If the mode is unavailable or no reply arrives, keep the default resize
handling. See [Check a mode]({{< relref "asking-the-terminal.md#check-a-mode" >}}).

Call the matching `disable_...` method to stop receiving the reports.
`restore()` disables them as part of cleanup.

## Better keys

The Kitty keyboard protocol can distinguish keys that older terminal
encodings report as the same byte. It can also report key releases and
associated text:

```rust
use std::io;

use uncurses_ratatui::DefaultTerminal;
use uncurses_ratatui::KittyKeyboardFlags;

fn set_keyboard_protocol(terminal: &mut DefaultTerminal) -> io::Result<()> {
    terminal.backend_mut().set_kitty_keyboard(Some(
        KittyKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES
            | KittyKeyboardFlags::REPORT_EVENT_TYPES
            | KittyKeyboardFlags::REPORT_ASSOCIATED_TEXT,
    ))
}
```

The terminal sends `KeyPress` and `KeyRelease` events when it supports
event-type reports. `set_modify_other_keys` selects the xterm
modifyOtherKeys protocol instead:

```rust
use std::io;

use uncurses_ratatui::DefaultTerminal;
use uncurses_ratatui::ModifyOtherKeysMode;

fn set_modify_other_keys(terminal: &mut DefaultTerminal) -> io::Result<()> {
    terminal
        .backend_mut()
        .set_modify_other_keys(ModifyOtherKeysMode::Mode2)
}
```

The protocols improve key details in different ways. Choose one based on
the terminals your app supports.

## Backspace mode

Some terminals use different bytes for Backspace and Delete. Use
`set_backspace_mode` to select the terminal's backspace behavior:

```rust
use std::io;

use uncurses_ratatui::DefaultTerminal;

fn set_backspace_mode(terminal: &mut DefaultTerminal) -> io::Result<()> {
    terminal.backend_mut().set_backspace_mode(true)
}
```

The backend remembers the selected setting and resets it when you call
`restore()`.

## Synchronized output

Request support once after setup. Pass each event from your event loop to this
handler:

```rust
use uncurses::ansi::mode::Mode;
use uncurses::event::Event;
use uncurses_ratatui::DefaultTerminal;

fn handle_sync_report(terminal: &mut DefaultTerminal, event: Event) -> Option<Event> {
    match event {
        Event::ModeReport {
            mode: Mode::SYNCHRONIZED_OUTPUT,
            setting,
        } => {
            terminal.backend_mut().set_synchronized_output(setting.is_available());
            None
        }
        event => Some(event),
    }
}
```

Send the request with `request_mode(Mode::SYNCHRONIZED_OUTPUT)`. Keep returned
events in your app's normal event handling. Synchronized output is off by
default. A supported terminal displays cell changes together. Otherwise, the
backend hides and restores a visible cursor around each update.

## Keep cleanup simple

The backend records each mode and setting that it changes. Call `restore()`
once when your app exits. It resets the modes, the colors, the cursor, and raw input mode. The backend
also attempts cleanup when Rust drops it. Clipboard writes are one-way
actions, so `restore()` does not change the copied data.
