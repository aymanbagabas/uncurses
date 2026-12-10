//! Query terminal colors with a Probe and print the replies.
//!
//! Run with `cargo run --example query_colors`. The probe selects the color
//! queries; `Probe::query_capabilities` sends the requests and returns a record
//! that the read loop fills. The example waits up to 300 milliseconds. Colors
//! without a reply remain unknown. Add `--truecolor` to select the initial
//! renderer profile.

use std::io::{self, Write};
use std::time::{Duration, Instant};

use uncurses::color::Profile;
use uncurses::event::Event;
use uncurses::probe::{Capabilities, Probe};
use uncurses::program::{Program, ProgramOptions};
use uncurses::terminal::{Stdin, Stdout, Terminal};

fn main() -> io::Result<()> {
    let mut program = Program::with_options(
        Terminal::stdio(),
        ProgramOptions {
            color_profile: std::env::args()
                .skip(1)
                .any(|arg| arg == "--truecolor")
                .then_some(Profile::TrueColor),
            ..ProgramOptions::default()
        },
    )?;
    program.init()?;

    let initial_profile = program.screen().color_profile();
    let result = query_colors(&mut program);
    program.finish()?;
    let caps = result?;

    println!("initial color profile: {initial_profile:?}");
    println!("foreground color: {:?}", caps.foreground_color());
    println!("background color: {:?}", caps.background_color());
    println!("cursor color: {:?}", caps.cursor_color());
    for (index, color) in caps.palette() {
        println!("palette {index}: {color:?}");
    }
    Ok(())
}

fn query_colors(program: &mut Program<Stdin, Stdout>) -> io::Result<Capabilities> {
    let mut probe = Probe::new(program.env());
    probe.foreground_color = true;
    probe.background_color = true;
    probe.cursor_color = true;
    probe.palette_colors = (0..16).collect();
    let mut caps = probe.query_capabilities(program.screen_mut(), true)?;
    program.screen_mut().flush()?;
    let deadline = Instant::now() + Duration::from_millis(300);
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        if !program.poll_event(Some(remaining))? {
            break;
        }
        while let Some(event) = program.try_read_event()? {
            caps.record(&event);
            if matches!(event, Event::PrimaryDeviceAttributes(_)) {
                return Ok(caps);
            }
        }
    }
    Ok(caps)
}
