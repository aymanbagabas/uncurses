//! Measure East Asian Ambiguous width with an explicit query.
//!
//! Run with `cargo run -p examples --example eaw_width` on a blank terminal row.
//! The probe writes U+2026, measures its cursor advance, then erases it.
//! The screen adopts the measured width for subsequent text.

use std::io;
use std::time::Duration;

use uncurses::probe::Probe;
use uncurses::program::{Program, ProgramOptions};
use uncurses::terminal::Terminal;

fn main() -> io::Result<()> {
    let program = Program::with_options(
        Terminal::stdio(),
        ProgramOptions {
            prefer_in_band_resize: false,
            ..ProgramOptions::default()
        },
    )?;
    let width: io::Result<_> = program.run(|program| {
        let mut probe = Probe::new(program.env());
        probe.eaw_width = program.screen().size().width >= 3;
        let caps = program.query_capabilities(&probe, Duration::from_millis(300))?;
        program.apply_defaults(&caps)?;
        Ok(caps.eaw_width())
    });
    match width? {
        Some(width) => println!("East Asian ambiguous width: {width} column(s)"),
        None => println!("East Asian ambiguous width: unknown"),
    }
    Ok(())
}
