---
title: The cursor
weight: 5
---

Ratatui hides the terminal cursor while it draws a frame. Set a cursor
position on the frame when the user must type into a field. The backend can
also set the cursor shape, the cursor color, and the mouse pointer shape.

## Show the text cursor

Call `frame.set_cursor_position` while drawing the input field. The
coordinates are relative to the whole terminal:

```rust
use ratatui::layout::Position;
use ratatui::Frame;

fn draw_input(frame: &mut Frame, text: &str, x: u16, y: u16) {
    frame.render_widget(text, frame.area());
    frame.set_cursor_position(Position::new(x, y));
}
```

Ratatui shows the cursor at the position you set. If you do not set a
position, Ratatui hides it for that frame.

## Change cursor style and color

Ratatui controls where the cursor is and whether it shows. The backend
controls how it looks. Reach the backend with `terminal.backend_mut()`, as
[Getting started]({{< relref "getting-started.md#reach-the-backend-through-the-ratatui-terminal" >}}) explains.

Use `set_cursor_style` to choose a block, underline, or bar cursor. Use
`set_cursor_color` to set its color. A text editor can show a bar cursor in
insert mode and a block cursor in normal mode:

```rust
use std::io;

use uncurses::color::Color;
use uncurses_ratatui::{CursorShape, DefaultTerminal};

fn show_mode(terminal: &mut DefaultTerminal, inserting: bool) -> io::Result<()> {
    let backend = terminal.backend_mut();
    if inserting {
        backend.set_cursor_style(CursorShape::Bar, true)?;
        backend.set_cursor_color(Color::rgb(255, 95, 135))
    } else {
        backend.set_cursor_style(CursorShape::Block, false)?;
        backend.reset_cursor_color()
    }
}
```

Call `reset_cursor_style()` when the app exits to give the user their own
cursor shape back. `restore()` also does this.

`CursorShape` has `Block`, `Underline`, and `Bar` choices. The second
argument to `set_cursor_style` selects blinking.

## Set the mouse pointer shape

Some terminals support a text pointer, a hand, or other pointer shapes.
Pass the terminal's shape name to `set_pointer_shape`:

```rust
use std::io;

use uncurses_ratatui::DefaultTerminal;

fn hover_link(terminal: &mut DefaultTerminal, over_link: bool) -> io::Result<()> {
    let backend = terminal.backend_mut();
    if over_link {
        backend.set_pointer_shape("pointer")
    } else {
        backend.reset_pointer_shape()
    }
}
```

Terminal support varies. `restore()` returns the cursor and pointer to
their normal settings. See [Mouse input]({{< relref "mouse.md" >}}) to track
the pointer.
