---
title: Keys and events
weight: 3
---

The backend sends keys, mouse input, paste, focus changes, and size changes
through one `Event` type. Your app chooses when to read events and what each
event means.

## Wait for a key

Use `read_event()` when your app can wait for input. The call blocks until
the terminal sends an event:

```rust
use std::io;

use uncurses::event::{Event, KeyCode};
use uncurses_ratatui::DefaultTerminal;

fn run(terminal: &mut DefaultTerminal) -> io::Result<()> {
    loop {
        terminal.draw(|frame| frame.render_widget("Press q to quit", frame.area()))?;
        if let Event::KeyPress(key) = terminal.backend_mut().read_event()? {
            if key.code == KeyCode::Char('q') {
                return Ok(());
            }
        }
    }
}
```

`KeyPress` reports a key going down. When the terminal supports key release
reports and your app enables them, the backend also sends `KeyRelease`.

## Match key combinations

`Key::matches` reads common key names and combinations. It ignores keypad
location, so `"enter"` matches either Enter key:

```rust
use uncurses::event::Key;

fn is_quit(key: &Key) -> bool {
    key.matches("q") || key.matches("ctrl+c") || key.matches("esc")
}
```

Use key codes when you want to inspect a key by its type, such as
`KeyCode::Char('q')` or `KeyCode::Enter`. Use `matches` when you want one
short binding string, such as `"shift+f1"` or `"alt+left"`.

## Add a timer

Use `poll_event(Some(duration))` when the app must wake for both input and
other work. `try_read_event()` then removes ready events without waiting:

```rust
use std::io;
use std::time::Duration;

use uncurses_ratatui::DefaultTerminal;

fn run(terminal: &mut DefaultTerminal) -> io::Result<()> {
    loop {
        terminal.draw(|frame| frame.render_widget("Animation frame", frame.area()))?;
        if terminal.backend_mut().poll_event(Some(Duration::from_millis(16)))? {
            while let Some(event) = terminal.backend_mut().try_read_event()? {
                if matches!(event, uncurses::event::Event::KeyPress(_)) {
                    return Ok(());
                }
            }
        }
        // Update animation state before the next frame.
    }
}
```

Pass `None` to `poll_event` to wait until an event arrives. See
[Async apps]({{< relref "async.md" >}}) to wait on a timer and input with
`tokio::select!`.

## Read pasted text

Turn on bracketed paste before you read events. A paste starts with
`PasteStart`, carries one or more byte chunks, and ends with `PasteEnd`.
Chunk boundaries can split a UTF-8 character, so collect the bytes before
you decode them:

```rust
use uncurses::event::Event;

fn collect_paste(event: Event, bytes: &mut Vec<u8>) -> Option<String> {
    match event {
        Event::PasteStart => {
            bytes.clear();
            None
        }
        Event::PasteChunk(chunk) => {
            bytes.extend_from_slice(&chunk);
            None
        }
        Event::PasteEnd { complete: true } => {
            Some(String::from_utf8_lossy(bytes).into_owned())
        }
        Event::PasteEnd { complete: false } => {
            bytes.clear();
            None
        }
        _ => None,
    }
}
```

Call `backend.enable_bracketed_paste()` during setup. Call
`backend.disable_bracketed_paste()` if you need to stop accepting paste
before the app exits. `restore()` also turns it off.

```rust
use std::io;

use uncurses_ratatui::DefaultTerminal;

fn enable_paste(terminal: &mut DefaultTerminal) -> io::Result<()> {
    terminal.backend_mut().enable_bracketed_paste()
}
```

## Watch focus and size

`FocusIn` and `FocusOut` tell you when the terminal window gains or loses
focus. `Resize` carries the new number of rows and columns. Ratatui updates
the frame area for each draw, so draw again after a resize:

```rust
use uncurses::event::Event;

fn describe(event: &Event) -> Option<String> {
    match event {
        Event::FocusIn => Some(String::from("window focused")),
        Event::FocusOut => Some(String::from("window unfocused")),
        Event::Resize(size) => Some(format!("{} rows, {} columns", size.row, size.col)),
        _ => None,
    }
}
```

Call `enable_focus_events()` to receive focus events. Resize events arrive
from the terminal input source.

## Put an event back

`unread_event(event)` places an event at the front of the backend's queue.
This helps when a helper reads an event that belongs to the main loop:

```rust
use std::io;

use uncurses::event::Event;
use uncurses_ratatui::DefaultTerminal;

fn keep_non_keys(terminal: &mut DefaultTerminal) -> io::Result<()> {
    let event = terminal.backend_mut().read_event()?;
    if !matches!(event, Event::KeyPress(_)) {
        terminal.backend_mut().unread_event(event);
    }
    Ok(())
}
```

## Share input settings

`event_source()` returns a shared handle to the decoder. Set legacy key
rules before reading, then let the backend read events:

```rust
use std::io;

use uncurses::event::DecoderFlags;
use uncurses_ratatui::UncursesBackend;

fn configure_keys() -> io::Result<()> {
    let mut backend = UncursesBackend::stdio()?;
    backend.init()?;
    let source = backend.event_source();
    source
        .lock()
        .unwrap()
        .set_decoder_flags(DecoderFlags::CTRL_I | DecoderFlags::DEL_IS_DELETE);
    drop(source);

    backend.restore()
}
```

Choose one reader at a time. Do not read from the backend and from a second
`EventSource` reader at the same time. See
[Async apps]({{< relref "async.md" >}}) for the shared async reader.
