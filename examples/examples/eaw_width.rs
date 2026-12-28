//! Measure East Asian Ambiguous width with an explicit query.
//!
//! Run with `cargo run -p examples --example eaw_width` on a blank terminal row.
//! The probe writes U+2026, measures its cursor advance, then erases it.
//! The screen adopts the measured width for subsequent text.

use std::io;
use std::time::Duration;

use uncurses::layout::Position;
use uncurses::program::{Probe, Program, ProgramOptions};
use uncurses::terminal::Terminal;

fn main() -> io::Result<()> {
    let mut program = Program::with_options(
        Terminal::stdio(),
        ProgramOptions {
            prefer_in_band_resize: false,
            ..ProgramOptions::default()
        },
    )?;
    let result: io::Result<_> = (|| {
        program.init()?;
        let mut probe = Probe::new(program.env());
        probe.eaw_width = program.screen().size().width >= 3;
        let caps = program.query_capabilities(&probe, Duration::from_millis(300))?;
        if probe.eaw_width {
            // The measurement erases its cells and leaves the cursor at
            // column zero. Update the screen before the next render.
            let screen = program.screen_mut();
            if let Some(position) = screen.tracked_cursor() {
                screen.set_tracked_cursor(Position::new(0, position.y));
            }
            screen.invalidate();
        }
        program.apply_defaults(&caps)?;
        Ok(caps.eaw_width())
    })();
    let finish = program.finish();
    let width = result?;
    finish?;
    match width {
        Some(width) => println!("East Asian ambiguous width: {width} column(s)"),
        None => println!("East Asian ambiguous width: unknown"),
    }
    Ok(())
}
