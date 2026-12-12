---
title: "The Ratatui backend"
weight: 10
---

The `uncurses-ratatui` crate connects [Ratatui](https://docs.rs/ratatui) widgets
to uncurses input and ANSI helpers. Ratatui compares frames and selects changed
cells. The backend encodes those cells directly into a buffered writer.
It owns a `Terminal` for raw mode and a shared `EventSource` for input.

The samples on this page target the current checkout.

## Install

Add the backend alongside Ratatui:

```toml
[dependencies]
uncurses-ratatui = { git = "https://github.com/aymanbagabas/uncurses" }
ratatui = "0.30"
```

The features mirror the core crate: `unicode-rs` (default), `icu`, and `async`.

## Setup and teardown

`UncursesBackend::stdio` creates a backend over process stdio. `init` enters
raw mode, and `enter_alt_screen` switches to the alternate screen. Give the
backend to a Ratatui `Terminal`. At the end, `restore` restores the terminal
state, even after an error in your app.

```rust
use std::io;

use uncurses_ratatui::UncursesBackend;

fn main() -> io::Result<()> {
    let mut backend = UncursesBackend::stdio()?;
    backend.init()?;
    backend.enter_alt_screen()?;
    let mut terminal = ratatui::Terminal::new(backend)?;
    let result = run(&mut terminal);
    let restore = terminal.backend_mut().restore();
    result.and(restore)
}

fn run(_: &mut uncurses_ratatui::DefaultTerminal) -> io::Result<()> {
    Ok(())
}
```

`UncursesBackend::with_options` accepts `BackendOptions`, which select bracketed
paste, mouse input, and legacy key mappings. `init` applies them. Pass Ratatui
`TerminalOptions` to `Terminal::with_options`. An inline viewport stays on the
main screen, so skip `enter_alt_screen`.
The backend attempts cleanup on Drop, including after setup errors.
A separate `Probe` selects queries.

```rust
use std::io;

use ratatui::{TerminalOptions, Viewport};
use uncurses::terminal::Terminal;
use uncurses_ratatui::{BackendOptions, UncursesBackend};

fn main() -> io::Result<()> {
    let backend_options = BackendOptions {
        bracketed_paste: false,
        ..BackendOptions::default()
    };

    let mut backend = UncursesBackend::with_options(Terminal::stdio(), backend_options)?;
    backend.init()?;
    let mut terminal = ratatui::Terminal::with_options(
        backend,
        TerminalOptions {
            viewport: Viewport::Inline(3),
        },
    )?;

    terminal.backend_mut().restore()
}
```

## Drawing and input

`terminal.draw` uses Ratatui widgets and frame differences.
The backend tracks adjacent cells, colors, and modifiers within each draw.
`flush()` flushes the output writer. Input comes from the shared event source.

```rust
use uncurses::event::Event;
use uncurses_ratatui::DefaultTerminal;

fn run(terminal: &mut DefaultTerminal) -> std::io::Result<()> {
    loop {
        terminal.draw(|frame| {
            frame.render_widget("Hello from ratatui, via uncurses", frame.area());
        })?;

        let backend = terminal.backend_mut();
        if !backend.poll_event(None)? {
            continue;
        }
        let Some(ev) = backend.try_read_event()? else {
            continue;
        };
        if let Event::KeyPress(_) = ev {
            break;
        }
    }
    Ok(())
}
```

`backend_mut` exposes `read_event`, `poll_event`, and `try_read_event`.
Each method produces uncurses `Event` values.
`terminal()` exposes the device and its environment.
`event_source()` shares the decoder for configuration or input handoff.
Use one input reader at a time.

Use `BackendOptions::mouse` for [mouse input]({{< relref "mouse-input.md" >}}).
`BackendOptions::bracketed_paste` enables [paste events]({{< relref "handling-paste.md" >}}).
The backend writes Ratatui colors as specified, including indexed and RGB colors.

{{< callout type="info" >}}
Select queries on `Probe::new(backend.terminal().env())`.
Write the probe through the backend, then flush once.
Pass identified replies to `caps.record(&ev)`.
The application detects DA1 and owns the deadline.
{{< /callout >}}

## Terminal modes and suspend

The backend sets other terminal modes, such as the window title, Kitty keyboard
flags, focus reports, cursor style, and terminal colors. It records each mode.
`restore` resets the recorded modes. `pause` resets them too, and `resume`
applies them again. On Unix, `suspend` pauses the session and stops the process.

The screen can hold other output after a pause, so call `terminal.clear()`
after `resume`. Ratatui then repaints the full frame.

```rust
use uncurses_ratatui::{DefaultTerminal, KittyKeyboardFlags};

fn run(terminal: &mut DefaultTerminal) -> std::io::Result<()> {
    let backend = terminal.backend_mut();
    backend.set_title("my app")?;
    backend.set_kitty_keyboard(Some(KittyKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES))?;
    backend.enable_focus_events()?;

    backend.pause()?;
    std::process::Command::new("vi").status()?;
    backend.resume()?;
    terminal.clear()?;
    Ok(())
}
```

See `examples/examples/ratatui_modes.rs` for a complete program.

## Cursor reports

Ratatui asks the backend for the cursor position when it builds an inline
terminal and when a draw finds a new size. The backend sends a cursor request
and waits up to 100 ms for the first cursor report. It drops the F3 key that a
row-1 report also spells, and puts the other events back for your loop. A
cursor report carries no
request ID, so an earlier request that still waits for its reply gives the
backend the wrong position.

A selected width measurement sends its own cursor request.
Use queries without cursor measurements for a bounded wait before `draw`.
A timeout leaves cursor replies pending.
This current-source fragment selects terminal-name discovery after terminal setup:

```rust
use std::time::{Duration, Instant};
use std::io::Write;

use uncurses_ratatui::Probe;
use uncurses::event::Event;

let backend = terminal.backend_mut();
let mut probe = Probe::new(backend.terminal().env());
probe.terminal_name = true;
let mut caps = probe.query_capabilities(backend, true)?;
backend.flush()?;
let mut keys = Vec::new();
let deadline = Instant::now() + Duration::from_millis(300);
'wait: while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
    if !backend.poll_event(Some(remaining))? {
        break;
    }
    while let Some(event) = backend.try_read_event()? {
        caps.record(&event);
        match event {
            Event::PrimaryDeviceAttributes(_) => break 'wait,
            Event::KeyPress(_) | Event::KeyRelease(_) => keys.push(event),
            _ => {}
        }
    }
}
for event in keys.into_iter().rev() {
    backend.unread_event(event);
}
terminal.draw(|frame| frame.render_widget("ready", frame.area()))?;
```

Apply the same rule to your own cursor requests: read each reply before the
next `draw`. See `examples/examples/ratatui_inline.rs` for this order.
Process other application events during collection, or retain them for the normal loop.
Keep identified late replies recordable after the deadline.

## Async input

With the `async` feature, the backend exposes its own `event_stream()` for a
`tokio::select!` loop. It yields the same events as the sync reads:

```rust
use std::time::Duration;

use tokio_stream::StreamExt;

let mut events = terminal.backend_mut().event_stream();
let mut tick = tokio::time::interval(Duration::from_millis(16));

loop {
    tokio::select! {
        maybe = events.next() => {
            let Some(ev) = maybe else { break };
            let _ev = ev?;
            // handle input
        }
        _ = tick.tick() => {
            terminal.draw(|frame| {
                frame.render_widget("async ratatui", frame.area());
            })?;
        }
    }
}
```

The stream shares the backend's decoder by handle, so you can hold it and still
call mutable backend methods in the same loop. Drop it before session restoration.
See the [async events guide]({{<
relref "async-events.md" >}}) for the full pattern.

See the `ratatui_minimal` example for the smallest complete program, and browse
the other `ratatui_*` examples for more, such as `ratatui_popup`,
`ratatui_inline`, `ratatui_user_input`, and `ratatui_modes`.
