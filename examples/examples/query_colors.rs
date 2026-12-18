//! Query terminal colors and print the replies.
//!
//! Run with `cargo run --example query_colors`. `Program::request_palette_colors`
//! requests the 16 palette entries in two batches of eight. The probe sends
//! the other color queries and returns a record for all replies.
//!
//! The example waits up to 300 milliseconds. Colors without a reply remain
//! unknown. Add `--truecolor` to select the initial renderer profile.

use std::io::{self, Write};
use std::time::{Duration, Instant};

use uncurses::color::Profile;
use uncurses::event::Event;
use uncurses::probe::{Capabilities, Probe};
use uncurses::program::{Program, ProgramOptions};
use uncurses::terminal::{Stdin, Stdout, Terminal};

fn main() -> io::Result<()> {
    let program = Program::with_options(
        Terminal::stdio(),
        ProgramOptions {
            color_profile: std::env::args()
                .skip(1)
                .any(|arg| arg == "--truecolor")
                .then_some(Profile::TrueColor),
            ..ProgramOptions::default()
        },
    )?;
    let replies: io::Result<_> = program.run(|program| {
        let initial_profile = program.screen().color_profile();
        Ok((initial_profile, query_colors(program)?))
    });
    let (initial_profile, caps) = replies?;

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
    program.request_palette_colors(&(0..16).collect::<Vec<_>>())?;
    let mut probe = Probe::new(program.env());
    probe.foreground_color = true;
    probe.background_color = true;
    probe.cursor_color = true;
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
