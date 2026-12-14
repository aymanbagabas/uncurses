---
title: Terminal features
weight: 7
---

Ratatui draws widgets. The backend also controls the terminal around them:
the window title, the clipboard, colors, and key reports. Call these methods
through `terminal.backend_mut()`, as
[Getting started]({{< relref "getting-started.md#reach-the-backend-through-the-ratatui-terminal" >}}) explains. Turn on only the
features that your app uses. `restore()` resets every mode and setting the
backend recorded.

| Your app wants to | Section |
| --- | --- |
| Name its window, copy text, or show progress in the tab | [Titles, clipboard, and progress](#titles-clipboard-and-progress) |
| Use a color theme across the whole terminal | [Colors](#colors) |
| React to focus, theme, or size changes | [Window and focus reports](#window-and-focus-reports) |
| Tell `Tab` from `Ctrl+I`, or see key releases | [Better keys](#better-keys) |
| Remove flicker from large redraws | [Synchronized output](#synchronized-output) |

## Titles, clipboard, and progress

Set a title for the terminal tab or window. A file viewer can show the
open file. An empty title resets it. The backend sends the title as it is.
Remove control characters from text that comes from outside the app, such
as a file name, because they can end the title and start a different
terminal command:

```rust
use std::io;

use uncurses_ratatui::DefaultTerminal;

fn show_file_name(terminal: &mut DefaultTerminal, name: &str) -> io::Result<()> {
    let name: String = name.chars().filter(|c| !c.is_control()).collect();
    terminal.backend_mut().set_title(&format!("{name} - viewer"))
}
```

`set_window_title` and `set_icon_title` set only one of the two titles.

Copy the user's selection to the system clipboard. Some systems, such as
X11, also have a primary selection for middle-click paste:

```rust
use std::io;

use uncurses_ratatui::DefaultTerminal;

fn copy_selection(terminal: &mut DefaultTerminal, selection: &str) -> io::Result<()> {
    let backend = terminal.backend_mut();
    backend.set_system_clipboard(selection.as_bytes())?;
    backend.set_primary_clipboard(selection.as_bytes())
}
```

Clipboard access depends on terminal support and its security policy. To
read clipboard data, call `request_system_clipboard()` or
`request_primary_clipboard()`, then handle `ClipboardStart`,
`ClipboardChunk`, and `ClipboardEnd` events.

Show the progress of long work in the terminal tab or taskbar, when the
terminal supports it. Ring the bell when the work is done, so a user in
another tab knows:

```rust
use std::io;

use uncurses_ratatui::DefaultTerminal;
use uncurses_ratatui::ProgressState;

fn show_progress(terminal: &mut DefaultTerminal, percent: u8) -> io::Result<()> {
    let backend = terminal.backend_mut();
    if percent < 100 {
        backend.set_progress_state(ProgressState::Normal(percent))
    } else {
        backend.reset_progress_state()?;
        backend.beep()
    }
}
```

## Colors

A theme can change the terminal's own colors, so the area outside your
widgets and the colors of child programs match it. Use `Color::rgb` to set
the default foreground, background, or cursor color. Use `set_palette_color`
to change one indexed color. Use `set_palette_colors` to change several
indexed colors with one request:

```rust
use std::io;

use uncurses_ratatui::DefaultTerminal;
use uncurses::color::Color;

fn apply_night_theme(terminal: &mut DefaultTerminal) -> io::Result<()> {
    let backend = terminal.backend_mut();
    backend.set_foreground_color(Color::rgb(230, 230, 230))?;
    backend.set_background_color(Color::rgb(24, 28, 38))?;
    backend.set_cursor_color(Color::rgb(255, 190, 80))?;
    backend.set_palette_colors(&[
        (1, Color::rgb(230, 90, 100)),
        (4, Color::rgb(90, 150, 255)),
    ])
}
```

Each setter has a matching `reset_...` method, and `restore()` resets all of
them. The terminal can choose whether to apply a color change. Use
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
the terminals your app supports. To set the Kitty flags only when the
terminal supports them, see
[Check the key protocol]({{< relref "asking-the-terminal.md#check-the-key-protocol" >}}).
[Keys and events]({{< relref "events.md#match-key-combinations" >}}) shows
how to match the keys that arrive.

## Synchronized output

A large redraw, such as a scrolled list, changes many cells. Some terminals
show these changes part by part, so the user sees a flicker or a half-drawn
frame. With synchronized output, a supported terminal shows each update
together.

Ask the terminal for support during setup. When the reply arrives in your
event loop, turn the feature on:

```rust
use std::io;

use uncurses::ansi::mode::{Mode, ModeSetting};
use uncurses::event::Event;
use uncurses_ratatui::DefaultTerminal;

fn run(terminal: &mut DefaultTerminal) -> io::Result<()> {
    terminal.backend_mut().request_mode(Mode::SYNCHRONIZED_OUTPUT)?;
    loop {
        terminal.draw(|frame| frame.render_widget("Press q to quit", frame.area()))?;
        match terminal.backend_mut().read_event()? {
            Event::ModeReport {
                mode: Mode::SYNCHRONIZED_OUTPUT,
                setting: ModeSetting::Set | ModeSetting::Reset,
            } => terminal.backend_mut().set_synchronized_output(true),
            Event::KeyPress(key) if key.matches("q") => return Ok(()),
            _ => {}
        }
    }
}
```

Terminals without support do not reply, or reply with a setting that the
example ignores. The feature stays off, and the backend hides a visible cursor
during each update instead. Either way, the app draws without a wait.

## Keep cleanup simple

The backend records each mode and setting that it changes. Call `restore()`
once when your app exits. It resets the modes, the colors, the cursor, and raw input mode. The backend
also attempts cleanup when Rust drops it. Clipboard writes are one-way
actions, so `restore()` does not change the copied data.
