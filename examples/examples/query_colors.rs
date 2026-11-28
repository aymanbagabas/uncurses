//! Query terminal colors with a Probe and print the replies.
//!
//! Run with `cargo run --example query_colors`. The probe selects the color
//! queries; `Probe::query_capabilities` sends the requests and returns a record that the
//! read loop fills. The example waits up to 300 milliseconds. Colors
//! without a reply remain unknown.

use std::io;
use std::time::{Duration, Instant};

use uncurses::program::{Capabilities, Probe, Program};
use uncurses::terminal::{Stdin, Stdout};

fn main() -> io::Result<()> {
    let mut program = Program::stdio()?;
    program.init()?;

    let result = query_colors(&mut program);
    program.finish()?;
    let caps = result?;

    println!("foreground color: {:?}", caps.foreground_color());
    println!("background color: {:?}", caps.background_color());
    println!("cursor color: {:?}", caps.cursor_color());
    for (index, color) in caps.palette() {
        println!("palette {index}: {color:?}");
    }
    Ok(())
}

fn query_colors(program: &mut Program<Stdin, Stdout>) -> io::Result<Capabilities> {
    let probe = Probe {
        foreground_color: true,
        background_color: true,
        cursor_color: true,
        palette_colors: (0..16).collect(),
        ..Probe::default()
    };
    let mut caps = probe.query_capabilities(program, &[])?;
    let deadline = Instant::now() + Duration::from_millis(300);
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        if !program.poll_event(Some(remaining))? {
            break;
        }
        while let Some(event) = program.try_read_event()? {
            if caps.record(&event) {
                return Ok(caps);
            }
        }
    }
    Ok(caps)
}
