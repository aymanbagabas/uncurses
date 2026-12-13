---
title: Getting started
weight: 1
---

This page shows how to add the backend to your project, connect it to a
terminal, and give the terminal back in good condition when your app exits.

## Add the crates

Add the backend, the core crate, and Ratatui to `Cargo.toml`:

```toml
[dependencies]
uncurses = { git = "https://github.com/aymanbagabas/uncurses" }
uncurses-ratatui = { git = "https://github.com/aymanbagabas/uncurses" }
ratatui = "0.30"
```

The core crate gives you the `Event` type, keys, and colors. The backend crate
has these optional features:

| Feature | What it adds |
| --- | --- |
| `unicode-rs` (default) | Character widths from the `unicode-width` crate. |
| `icu` | Character widths from ICU data, as an alternative to `unicode-rs`. |
| `async` | `event_stream()`, for apps that use `async` and `await`. See [Async apps]({{< relref "async.md" >}}). |

## The three steps

Every app follows the same three steps:

1. **Connect.** Create an `UncursesBackend`. This step does not change the
   terminal.
2. **Start.** Call `init()` to take control of the keyboard. Then turn on
   the features that you want, such as the alt screen or the mouse.
3. **Restore.** Call `restore()` before your app exits. The backend undoes
   every change that it made, in one call.

```rust
use std::io;

use uncurses::event::Event;
use uncurses_ratatui::{DefaultTerminal, UncursesBackend};

fn main() -> io::Result<()> {
    // 1. Connect.
    let mut backend = UncursesBackend::stdio()?;
    // 2. Start.
    backend.init()?;
    backend.enter_alt_screen()?;
    let mut terminal = ratatui::Terminal::new(backend)?;

    let result = run(&mut terminal);

    // 3. Restore, even when `run` failed.
    let restore = terminal.backend_mut().restore();
    result.and(restore)
}

fn run(terminal: &mut DefaultTerminal) -> io::Result<()> {
    loop {
        terminal.draw(|frame| frame.render_widget("Press q to quit", frame.area()))?;
        if let Event::KeyPress(key) = terminal.backend_mut().read_event()?
            && key.matches("q")
        {
            return Ok(());
        }
    }
}
```

Keep the app code in its own function, like `run` above. Then the `?`
operator can leave `run` early, and `main` still gets to call `restore`.

## Three types work together

The sample uses three types. Two of them are named `Terminal`:

| Type | Job |
| --- | --- |
| `uncurses::terminal::Terminal` | Holds the input handle, the output handle, and the environment variables of one terminal device. |
| `UncursesBackend` | Implements Ratatui's `Backend` trait. It writes cells, reads events, and records each terminal mode that it changes. |
| `ratatui::Terminal` | Owns the backend. It keeps the frame buffers and the viewport, and it tells the backend what to draw. |

`UncursesBackend::stdio()` builds the uncurses `Terminal` for you.
`DefaultTerminal` is a short name for
`ratatui::Terminal<UncursesBackend<Stdin, Stdout>>`, the Ratatui terminal
that `stdio()` gives you.

## Reach the backend through the Ratatui terminal

`ratatui::Terminal::new(backend)` moves the backend into the Ratatui
terminal. From then on, the Ratatui terminal owns it. Call
`terminal.backend_mut()` to borrow the backend for input, modes, and
terminal features:

```rust
use std::io;

use uncurses::event::Event;
use uncurses_ratatui::DefaultTerminal;

fn wait_for_quit(terminal: &mut DefaultTerminal) -> io::Result<()> {
    let backend = terminal.backend_mut();
    backend.set_title("My app")?;
    while !matches!(backend.read_event()?, Event::KeyPress(key) if key.matches("q")) {}

    // The `backend` borrow ends above, so the terminal can draw again.
    terminal.draw(|frame| frame.render_widget("Goodbye", frame.area()))?;
    Ok(())
}
```

`backend_mut()` returns a mutable borrow, so Rust lets you use either the
backend or the Ratatui terminal at one time, not both. Finish with the
backend before you call `terminal.draw`. Call `backend_mut()` again when you
need the backend later.

With crossterm, an app usually writes commands straight to standard output.
Here, each change goes through the backend instead. Then the backend can
record the change and undo it in `restore()`.

A Ratatui terminal can also borrow the backend instead of owning it. Pass
`&mut backend` to `ratatui::Terminal::new`. Then your code keeps the backend
and can build a new Ratatui terminal around it later. See
[Switch between inline and fullscreen]({{< relref "fullscreen-and-inline.md#switch-between-inline-and-fullscreen" >}}).

## What `init` does

`init()` puts the terminal in *raw mode*. In raw mode, each key arrives at
your app as soon as the user presses it. The terminal does not show the key,
and `Ctrl+C` arrives as a key instead of stopping the program.

`init()` turns on nothing else. You choose each extra feature:

| You want | Call |
| --- | --- |
| A full-screen app | `enter_alt_screen()` |
| Mouse clicks and the scroll wheel | `enable_mouse(MouseTracking::default())` |
| Pasted text as one event | `enable_bracketed_paste()` |
| Events when the window gains or loses focus | `enable_focus_events()` |
| Key releases and more key combinations | `set_kitty_keyboard(Some(flags))` |

The backend remembers each mode and setting that it changes. `restore()`
resets those changes.

## If something goes wrong

The backend also cleans up when it is dropped. If your app returns early
or panics, Rust drops the backend and the terminal goes back to normal.
A drop cannot return an error, so it prints cleanup errors to standard error.
Call `restore()` yourself when you want to handle those errors.

{{< callout type="info" >}}
A panic message prints before the cleanup runs. On the alt screen, the
message can disappear when the backend leaves the alt screen. Write
important errors after `restore()` returns.
{{< /callout >}}

## Choose where the app connects

`UncursesBackend::stdio()` uses the standard input and output of the
process. This is the right choice for most apps.

Use `UncursesBackend::open()` when standard input or output can be a pipe or
a file. It opens the controlling terminal device directly: `/dev/tty` on
Unix, and `CONIN$` and `CONOUT$` on Windows. The user can still see and use
your app:

```rust
use std::io::{self, Read};

use uncurses::event::Event;
use uncurses_ratatui::UncursesBackend;

fn main() -> io::Result<()> {
    // Read the piped data first: `cat notes.txt | my-app`.
    let mut piped = String::new();
    io::stdin().read_to_string(&mut piped)?;

    // Then draw on the terminal, not on the pipe.
    let mut backend = UncursesBackend::open()?;
    backend.init()?;
    backend.enter_alt_screen()?;
    let mut terminal = ratatui::Terminal::new(backend)?;

    let result = (|| loop {
        terminal.draw(|frame| {
            frame.render_widget(format!("{} lines from the pipe", piped.lines().count()), frame.area());
        })?;
        if let Event::KeyPress(_) = terminal.backend_mut().read_event()? {
            return Ok(());
        }
    })();

    let restore = terminal.backend_mut().restore();
    result.and(restore)
}
```

With `open()`, the terminal type is `ratatui::Terminal<UncursesBackend<TtyInput, TtyOutput>>`.
The `DefaultTerminal` alias names the `stdio()` type.

## Use your own terminal handle

`UncursesBackend::new` takes an uncurses `Terminal`. Build one when you want
to choose the input, the output, or the environment variables yourself. For
example, a test can give the app a fixed `TERM` value:

```rust
use std::io;

use uncurses::terminal::{EnvList, Terminal, stdin, stdout};
use uncurses_ratatui::UncursesBackend;

fn main() -> io::Result<()> {
    let mut env = EnvList::from_process();
    env.set("TERM", "xterm-256color");
    let device = Terminal::new(stdin(), stdout(), env);

    let mut backend = UncursesBackend::new(device)?;
    backend.init()?;
    backend.restore()
}
```

## Older key encodings

Some keys send the same bytes as other keys in older terminals. For example,
`Tab` and `Ctrl+I` both send byte 9. By default, the backend reads byte 9
as `Tab`. `BackendOptions` lets you choose the other meaning:

```rust
use std::io;

use uncurses::event::DecoderFlags;
use uncurses::terminal::Terminal;
use uncurses_ratatui::{BackendOptions, UncursesBackend};

fn main() -> io::Result<()> {
    let options = BackendOptions {
        // init() applies these flags. Use event_source() for later changes.
        legacy_keys: DecoderFlags::CTRL_I | DecoderFlags::DEL_IS_DELETE,
    };
    let mut backend = UncursesBackend::with_options(Terminal::stdio(), options)?;
    backend.init()?;
    backend.restore()
}
```

Terminals with the Kitty keyboard protocol send different bytes for these
keys, so they do not need these options. See
[Terminal features]({{< relref "terminal-features.md#better-keys" >}}).

## Next steps

- [Fullscreen and inline]({{< relref "fullscreen-and-inline.md" >}}): choose
  where your app draws.
- [Keys and events]({{< relref "events.md" >}}): build the main loop.
- [Terminal features]({{< relref "terminal-features.md" >}}): use
  `backend_mut()` to set titles, colors, and key protocols.
- [Pause, resume, and suspend]({{< relref "pause-and-suspend.md" >}}): give
  the terminal to another program and take it back.
