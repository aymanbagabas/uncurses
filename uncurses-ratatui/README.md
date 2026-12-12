# uncurses-ratatui

[![CI](https://github.com/aymanbagabas/uncurses/actions/workflows/ci.yml/badge.svg)](https://github.com/aymanbagabas/uncurses/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](../LICENSE)
[![Rust 1.88+](https://img.shields.io/badge/rust-1.88%2B-orange.svg)](https://www.rust-lang.org)
[![Website](https://img.shields.io/badge/website-uncurses.org-blue.svg)](https://uncurses.org)

A [ratatui](https://ratatui.rs) `Backend` with [uncurses](../uncurses/) input
and ANSI output. Ratatui compares frames and selects changed cells.
`UncursesBackend` encodes those cells directly and flushes a buffered writer.
It owns a `Terminal` for raw mode and a shared `EventSource` for input.

Read the [Ratatui guide](https://uncurses.org/docs/ratatui/) for setup, input,
inline views, terminal features, queries, and pause or suspend.

<p align="center">
  <img src="https://media.githubusercontent.com/media/aymanbagabas/uncurses/main/assets/ratatui_popup.gif" width="440" alt="Ratatui popup rendered through uncurses">
</p>

## Usage

This sample targets the current checkout. `UncursesBackend::stdio()` creates the
backend. `init()` enters raw mode, and `enter_alt_screen()` switches to the alt
screen. `draw()` renders widgets, and `backend_mut().read_event()` reads input.

```rust,ignore
use ratatui::widgets::Paragraph;
use uncurses::event::{Event, Key};
use uncurses_ratatui::UncursesBackend;

fn main() -> std::io::Result<()> {
    let mut backend = UncursesBackend::stdio()?;
    backend.init()?;
    backend.enter_alt_screen()?;
    let mut terminal = ratatui::Terminal::new(backend)?;
    let result = (|| {
        let q: Key = "q".parse().unwrap();
        loop {
            terminal.draw(|frame| {
                frame.render_widget(
                    Paragraph::new("from ratatui, via uncurses, press q to quit"),
                    frame.area(),
                );
            })?;

            let ev = terminal.backend_mut().read_event()?;
            if matches!(ev, Event::KeyPress(k) if k == q) {
                break;
            }
        }
        Ok(())
    })();
    let restore = terminal.backend_mut().restore();
    result.and(restore)
}
```

`restore()` reports restoration errors when the session succeeds.
The backend also attempts cleanup on Drop, including after setup errors.

Methods such as `enable_bracketed_paste()` and `enable_mouse()` turn on terminal modes.
`BackendOptions` selects the legacy key mappings that `init()` applies.
`terminal()` exposes the device and environment. `event_source()` shares the decoder.
`try_read_event()` returns `io::Result<Option<Event>>`.
The `async` feature adds `event_stream()` over the same source.
Select queries on `Probe::new(backend.terminal().env())`, then write through
the backend's `std::io::Write` implementation. Flush once after all probes.
Pass identified replies to `caps.record(&ev)` and detect DA1 in your loop.
Use a deadline and preserve keys for the application.
Backend methods set other terminal modes, such as the window title, Kitty
keyboard flags, focus reports, and terminal colors. The backend records each
mode. `pause()` and `restore()` reset them, and `resume()` applies them again.
`suspend()` pauses the session and stops the process on Unix.
Ratatui asks for the
cursor position during inline setup and on a resized draw. The backend sends the
request and waits for the first cursor report. It drops the F3 key that a row-1
report also spells, and puts other events back for your loop. So query after you
build the terminal. Select capability queries without cursor measurements for
a bounded wait before `draw`. A timeout leaves cursor replies pending.
Read replies to your own cursor requests before the next `draw`.

That's the shape of it; the full API and guides live at
[uncurses.org](https://uncurses.org).

## Install

Install v0.0.9 from
[crates.io](https://crates.io/crates/uncurses-ratatui):

```toml
[dependencies]
uncurses = "0.0.9"
uncurses-ratatui = "0.0.9"
ratatui = "0.30"
```

Use the [v0.0.9 API reference](https://docs.rs/uncurses-ratatui/0.0.9).
Checkout examples follow their source revision. Use matching git dependencies
for unreleased APIs.

Features mirror the core crate: `unicode-rs` *(default)*, `icu`, and runtime-agnostic
`async` for `event_stream()` with no tokio dependency.

## Credits

Built on [ratatui](https://ratatui.rs) and [uncurses](../uncurses/), which in
turn tips its hat to [ncurses](https://invisible-island.net/ncurses/),
[ultraviolet](https://github.com/charmbracelet/ultraviolet), and
[colorprofile](https://github.com/charmbracelet/colorprofile).

## License

MIT. See [LICENSE](../LICENSE).
