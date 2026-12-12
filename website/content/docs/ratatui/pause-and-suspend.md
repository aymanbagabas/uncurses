---
title: Pause, resume, and suspend
weight: 9
---

Pause the backend when another program must use the terminal. The backend
restores normal keyboard input and resets the modes it enabled. It keeps
the saved mode settings, so your app can resume with one call.

## Open an editor

Call `pause()` before you start the editor. Call `resume()` after it exits.
Then call `terminal.clear()` so Ratatui draws the whole screen again:

```rust
use std::io;
use std::process::Command;

use uncurses_ratatui::DefaultTerminal;

fn edit(terminal: &mut DefaultTerminal) -> io::Result<()> {
    terminal.backend_mut().pause()?;
    let editor = Command::new("vi").status();
    let resume = terminal.backend_mut().resume();

    // Resume even if the editor could not start.
    editor?;
    resume?;
    terminal.clear()?;
    Ok(())
}
```

The terminal may contain text from the editor when `resume()` returns.
`clear()` asks Ratatui to paint a new full frame.

## Suspend on Unix

On Unix, `suspend()` pauses the terminal and sends the process a stop signal.
The shell returns when the user types `fg`. Then call `resume()` and clear
the screen:

```rust
#[cfg(unix)]
fn suspend_and_resume(terminal: &mut uncurses_ratatui::DefaultTerminal) -> std::io::Result<()> {
    terminal.backend_mut().suspend()?;
    terminal.backend_mut().resume()?;
    terminal.clear()?;
    Ok(())
}
```

The user can run shell commands while the app is stopped. When the app
continues, its terminal modes are active again.

## Restore instead of pausing

Use `pause()` and `resume()` when your app will continue. The backend keeps
its mode record during a pause.

Use `restore()` when your app will exit. It resets the recorded modes and
forgets them. The backend also restores the terminal when it is dropped,
unless the app has paused it.

The `ratatui_modes` example shows pause, resume, and suspend in one app.
