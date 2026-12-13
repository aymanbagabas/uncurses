---
title: Async apps
weight: 6
---

Enable the backend's `async` feature to read terminal input as a stream.
Then use `tokio::select!` to wait for input and a timer in the same loop.
The stream yields the same `Event` values as `read_event()`.

## Enable the feature

Add the feature to your dependency:

```toml
[dependencies]
uncurses = { git = "https://github.com/aymanbagabas/uncurses", features = ["async"] }
uncurses-ratatui = { git = "https://github.com/aymanbagabas/uncurses", features = ["async"] }
ratatui = "0.30"
tokio = { version = "1", features = ["macros", "rt-multi-thread", "time"] }
tokio-stream = "0.1"
```

## Read input and draw on a timer

This app shows a frame counter. The timer updates it about every 16
milliseconds, and `q` quits the app. The loop can draw through the backend
while the stream stays open:

```rust
use std::io;
use std::time::Duration;

use tokio_stream::StreamExt;
use uncurses::event::Event;
use uncurses_ratatui::{DefaultTerminal, UncursesBackend};

#[tokio::main]
async fn main() -> io::Result<()> {
    let mut backend = UncursesBackend::stdio()?;
    backend.init()?;
    backend.enter_alt_screen()?;
    let mut terminal = ratatui::Terminal::new(backend)?;

    let result = run(&mut terminal).await;
    let restore = terminal.backend_mut().restore();
    result.and(restore)
}

async fn run(terminal: &mut DefaultTerminal) -> io::Result<()> {
    let mut events = terminal.backend_mut().event_stream();
    let mut tick = tokio::time::interval(Duration::from_millis(16)); // ~60 FPS
    let mut frames = 0u64;

    loop {
        tokio::select! {
            event = events.next() => {
                let Some(event) = event else {
                    return Ok(());
                };
                if let Event::KeyPress(key) = event?
                    && key.matches("q")
                {
                    return Ok(());
                }
            }
            _ = tick.tick() => {
                frames = frames.wrapping_add(1);
                terminal.draw(|frame| {
                    frame.render_widget(
                        format!("Async frame {frames}. Press q to quit."),
                        frame.area(),
                    );
                })?;
            }
        }
    }
}
```

Run `cargo run --example ratatui_async` to see the counter update.

## Draw and read in one task

The stream and `read_event`, `try_read_event`, and `poll_event` all use the
same input source. Choose one reader for the lifetime of the loop. Do not
read from the stream and a synchronous method at the same time.

Poll the stream in the task that draws, as the example does. Do not move the
stream to a separate task that forwards events over a channel. The backend
also reads input for Ratatui:

- Ratatui asks for the cursor position when it creates an inline terminal,
  when an inline viewport resizes, and in `Terminal::clear`. A separate
  reader can take that reply first. Ratatui then gets `(0, 0)` and puts the
  viewport in the wrong place. See
  [Ratatui asks too]({{< relref "asking-the-terminal.md#ratatui-asks-too" >}}).
- During `pause()`, another program owns the terminal. A separate reader
  that keeps running can take that program's input. See
  [Pause, resume, and suspend]({{< relref "pause-and-suspend.md" >}}).

When the drawing task also polls the stream, the stream is idle while
Ratatui waits for a reply or while an editor runs.

The `async` feature uses `futures-core`; it does not require Tokio. The
example uses Tokio for its timer and `select!` macro.
