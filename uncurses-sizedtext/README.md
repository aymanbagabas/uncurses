# uncurses-sizedtext

Kitty [text sizing](https://sw.kovidgoyal.net/kitty/text-sizing-protocol/)
for [`uncurses`](../uncurses/) screens.

`SizedText` is a screen region that shows one block of text at a larger or
fractional font size. Place it on a screen like other content. The screen
draws the block when it appears or moves, and erases it when it leaves.
When other text covers part of the block, the area shows that text instead.

`query` and `Detector` test whether the terminal supports text sizing.
Send the query with the capability probe, pass each reply event to the
detector, and use `SizedText` when it reports full support.

```rust
use std::sync::Arc;
use std::time::{Duration, Instant};

use uncurses::ansi::text_sizing::TextSizing;
use uncurses::buffer::SurfaceMut;
use uncurses::layout::Position;
use uncurses::event::Event;
use uncurses::program::{Probe, Program};
use uncurses::style::Style;
use uncurses::terminal::{Stdin, Stdout};
use uncurses::text::TextSurface;
use uncurses_sizedtext::{Detector, SizedText, Support, query};

fn main() -> std::io::Result<()> {
    let mut program = Program::stdio()?;
    let result = run(&mut program);
    let finish = program.finish();
    result.and(finish)
}

fn run(program: &mut Program<Stdin, Stdout>) -> std::io::Result<()> {
    program.init()?;
    program.enter_alt_screen()?;

    let probe = Probe::default();
    // The query needs five columns. A narrower window skips it.
    let extra = if program.screen().size().width >= 5 { query() } else { Vec::new() };
    let mut caps = probe.query_capabilities(program, &extra)?;
    let mut detector = Detector::new();
    let deadline = Instant::now() + Duration::from_millis(500);
    'wait: while let Some(timeout) = deadline.checked_duration_since(Instant::now()) {
        if !program.poll_event(Some(timeout))? {
            break;
        }
        while let Some(event) = program.try_read_event()? {
            caps.record(&event);
            if detector.record(&event).is_some() {
                break 'wait;
            }
        }
    }
    program.apply_capabilities(&probe, &caps)?;

    let screen = program.screen_mut();
    if detector.support() == Some(Support::Full) {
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
