---
title: Mouse input
weight: 4
---

The backend reports mouse clicks, releases, wheel motion, and pointer
movement. Ratatui gives your app rectangles for its widgets, so you can test
which widget received a click.

## Turn on mouse input

Call `enable_mouse(MouseTracking::default())` during setup. This reports
button presses, releases, and wheel events:

```rust
use std::io;

use uncurses_ratatui::{MouseTracking, UncursesBackend};

fn enable_mouse() -> io::Result<()> {
    let mut backend = UncursesBackend::stdio()?;
    backend.init()?;
    backend.enable_mouse(MouseTracking::default())?;
    backend.restore()
}
```

`MouseTracking::MOTION` also reports pointer movement when no button is
pressed. `MouseTracking::PIXELS` asks for pixel coordinates on terminals
that support them. Use pixel tracking only when your app needs exact pixel
positions. In that mode, convert the pixel position to a cell before you
compare it with Ratatui rectangles.

```rust
use std::io;

use uncurses_ratatui::{MouseTracking, UncursesBackend};

fn enable_hover_and_pixels() -> io::Result<()> {
    let mut backend = UncursesBackend::stdio()?;
    backend.init()?;
    backend.enable_mouse(MouseTracking::MOTION | MouseTracking::PIXELS)?;
    backend.restore()
}
```

## Use a click with a widget

Mouse positions start at `(0, 0)` in the upper-left corner. In normal
tracking mode, the position uses cells. `Rect::contains` checks if a point
falls inside a widget area:

```rust
use ratatui::layout::{Position, Rect};
use uncurses::event::{Mouse, MouseButton};

fn clicked_button(mouse: Mouse, button_area: Rect) -> bool {
    mouse.button == MouseButton::Left
        && button_area.contains(Position::new(mouse.x, mouse.y))
}
```

Save the widget rectangle when you draw the frame. Use it when you handle
`Event::MouseClick`:

```rust
use uncurses::event::{Event, MouseButton};

fn handle_click(event: Event, button_area: ratatui::layout::Rect) -> bool {
    match event {
        Event::MouseClick(mouse) => {
            mouse.button == MouseButton::Left
                && button_area.contains(ratatui::layout::Position::new(mouse.x, mouse.y))
        }
        _ => false,
    }
}
```

The backend uses these event variants:

| Event | Typical use |
| --- | --- |
| `MouseClick` | Activate a widget when a button is pressed. |
| `MouseRelease` | Finish a drag or a held-button action. |
| `MouseMove` | Track a drag, or track hover with `MOTION`. |
| `MouseWheel` | Scroll a list or change a value. |

`MouseButton` identifies the left, middle, and right buttons, each wheel
direction, and extra buttons when the terminal reports them.

## Disable mouse input

Call `disable_mouse()` when mouse input is no longer needed. `restore()`
also disables every mouse mode that the backend enabled.

See the `ratatui_modes` example for a full app that enables mouse events and
shows each event in a widget.
