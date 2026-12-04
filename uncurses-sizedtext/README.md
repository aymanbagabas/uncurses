# uncurses-sizedtext

Kitty [text sizing](https://sw.kovidgoyal.net/kitty/text-sizing-protocol/)
for [`uncurses`](../uncurses/) screens.

`SizedText` is a screen region that shows one block of text at a larger or
fractional font size. Place it on a screen like other content. The screen
draws the block when it appears or moves, and erases it when it leaves.
When other text covers part of the block, the area shows that text instead.

`Probe` tests whether the terminal supports text sizing. Write it after the
core probe with one Primary DA terminator, pass each reply to its
`Capabilities` record, and use `SizedText` when it reports full support. The
query moves the cursor and erases cells, so invalidate the screen and its
tracked cursor before you render again.

```rust
use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};

use uncurses::ansi::text_sizing::TextSizing;
use uncurses::buffer::SurfaceMut;
use uncurses::layout::Position;
use uncurses::event::{Event, KeyCode};
use uncurses::program::{Probe, Program};
use uncurses::style::Style;
use uncurses::terminal::{Stdin, Stdout};
use uncurses::text::TextSurface;
use uncurses_sizedtext::{SizedText, Support};

fn main() -> std::io::Result<()> {
    let mut program = Program::stdio()?;
    let result = run(&mut program);
    let finish = program.finish();
    result.and(finish)
}

fn run(program: &mut Program<Stdin, Stdout>) -> std::io::Result<()> {
    program.init()?;
    program.enter_alt_screen()?;

    let core_probe = Probe::new(program.env());
    let mut sized_probe = uncurses_sizedtext::Probe::new(program.env());
    // The query needs five columns. A narrower window skips it.
    sized_probe.support = program.screen().size().width >= 5;
    let screen = program.screen_mut();
    let mut caps = core_probe.query_capabilities(screen, false)?;
    let mut sized = sized_probe.query_capabilities(screen, true)?;
    screen.invalidate();
    screen.invalidate_tracked_cursor();
    screen.flush()?;
    let mut input = Vec::new();
    let deadline = Instant::now() + Duration::from_millis(500);
    'wait: while let Some(timeout) = deadline.checked_duration_since(Instant::now()) {
        if !program.poll_event(Some(timeout))? {
            break;
        }
        while let Some(event) = program.try_read_event()? {
            caps.record(&event);
            sized.record(&event);
            match event {
                Event::PrimaryDeviceAttributes(_) => break 'wait,
                // A cursor report on the first row can arrive as F3 first.
                Event::KeyPress(key)
                    if sized_probe.support
                        && sized.support().is_none()
                        && key.code == KeyCode::F(3) => {}
                Event::CursorPosition { .. } => {}
                event => input.push(event),
            }
        }
    }
    for event in input.into_iter().rev() {
        program.unread_event(event);
    }
    program.apply_defaults(&caps)?;

    let screen = program.screen_mut();
    if sized.support() == Some(Support::Full) {
        let sizing = TextSizing { scale: 2, width: 5, ..TextSizing::default() };
        screen.place(Position::new(0, 0), Arc::new(SizedText::new(1, "Hello", sizing)?));
    } else {
        screen.set_str((0, 0), "Hello", Style::new());
    }
    screen.set_str((0, 3), "Press a key to quit.", Style::new());
    screen.render()?;
    loop {
        if let Event::KeyPress(_) = program.read_event()? {
            return Ok(());
        }
    }
}
```

The query writes blank sized text at the start of the cursor row and the row
below it, then erases it. Send it before you draw, on a blank screen at least
five columns wide.
See the [API reference](https://docs.rs/uncurses-sizedtext) for details.

Run the [`sized_text_drag` example](https://github.com/aymanbagabas/uncurses/blob/main/examples/examples/sized_text_drag.rs)
in Kitty with `cargo run -p examples --example sized_text_drag`.
