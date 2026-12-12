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
use ratatui::widgets::Paragraph;
use ratatui::Frame;

fn draw_input(frame: &mut Frame, text: &str, x: u16, y: u16) {
    frame.render_widget(Paragraph::new(text), frame.area());
    frame.set_cursor_position(Position::new(x, y));
}
```

Ratatui shows the cursor at the position you set. If you do not set a
position, Ratatui hides it for that frame.

## Change cursor style and color

Use `set_cursor_style` to choose a block, underline, or bar cursor. Use
`set_cursor_color` to set its color:

```rust
use std::io;

use uncurses::color::Color;
use uncurses_ratatui::{CursorShape, UncursesBackend};

fn style_cursor() -> io::Result<()> {
    let mut backend = UncursesBackend::stdio()?;
    backend.init()?;
    backend.set_cursor_style(CursorShape::Bar, true)?;
    backend.set_cursor_color(Color::rgb(255, 95, 135))?;

    // Reset each setting when the app no longer needs it.
    backend.reset_cursor_style()?;
    backend.reset_cursor_color()?;
    backend.restore()
}
```

`CursorShape` has `Block`, `Underline`, and `Bar` choices. The second
argument to `set_cursor_style` selects blinking.

## Set the mouse pointer shape

Some terminals support a text pointer, a hand, or other pointer shapes.
Pass the terminal's shape name to `set_pointer_shape`:

```rust
use std::io;

use uncurses_ratatui::UncursesBackend;

fn style_pointer() -> io::Result<()> {
    let mut backend = UncursesBackend::stdio()?;
    backend.init()?;
    backend.set_pointer_shape("pointer")?;
    backend.reset_pointer_shape()?;
    backend.restore()
}
```

Terminal support varies. `restore()` returns the cursor and pointer to
their normal settings.
