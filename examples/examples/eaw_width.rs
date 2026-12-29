//! Measure East Asian Ambiguous width with an explicit query.
//!
//! Run with `cargo run -p examples --example eaw_width` on a blank terminal row.
//! The probe writes U+2026, measures its cursor advance, then erases it.
//! The screen adopts the measured width for subsequent text.

use std::io::{self, Write};
use std::time::{Duration, Instant};

use uncurses::event::Event;
use uncurses::layout::Position;
use uncurses::probe::Probe;
use uncurses::program::{Program, ProgramOptions};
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
        let screen = program.screen_mut();
        let mut caps = probe.query_capabilities_terminated(screen)?;
        if probe.eaw_width {
            if let Some(position) = screen.tracked_cursor() {
                screen.set_tracked_cursor(Position::new(0, position.y));
            }
            screen.invalidate();
        }
        screen.flush()?;
        let deadline = Instant::now() + Duration::from_millis(300);
        'wait: while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            if !program.poll_event(Some(remaining))? {
                break;
            }
            while let Some(event) = program.try_read_event()? {
                caps.record(&event);
                if matches!(event, Event::PrimaryDeviceAttributes(_)) {
                    break 'wait;
                }
            }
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
