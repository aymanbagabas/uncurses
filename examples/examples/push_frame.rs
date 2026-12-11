//! Build each frame in one buffer with the `push_*` sequence functions.
//!
//! ANSI `push_*` functions append sequences to a `Vec<u8>`. Most return
//! nothing. Functions that validate input return `io::Result`. This example
//! shows mode and SGR changes, then animates three progress bars. Each frame
//! moves the cursor with `push_cuu`, rewrites rows with `push_cha` and
//! `push_el`, then reaches the output with one `write_all`.
//!
//! Run with `cargo run --example push_frame`. It runs for a few seconds and
//! needs no raw mode.

use std::io::Write;
use std::thread::sleep;
use std::time::Duration;

use uncurses::ansi::cursor::{push_cha, push_cuu};
use uncurses::ansi::mode::{Mode, push_reset_mode, push_set_mode};
use uncurses::ansi::screen::push_el;
use uncurses::ansi::sgr::push_sgr;

const BARS: [&str; 3] = ["fetch", "build", "test"];
const WIDTH: u16 = 30;
const FRAMES: u16 = 60;

fn main() -> std::io::Result<()> {
    let mut out = std::io::stdout().lock();
    let mut frame = Vec::with_capacity(256);

    push_set_mode(&mut frame, &[Mode::BRACKETED_PASTE]);
    push_sgr(&mut frame, &[&[1]]);
    frame.extend_from_slice(b"push frame: bold label");
    push_sgr(&mut frame, &[]);
    push_reset_mode(&mut frame, &[Mode::BRACKETED_PASTE]);
    frame.push(b'\n');
    out.write_all(&frame)?;

    // Reserve one row for each bar, then draw over those rows.
    out.write_all(&b"\n".repeat(BARS.len()))?;

    for tick in 0..=FRAMES {
        frame.clear();
        push_cuu(&mut frame, BARS.len() as u16);
        for (i, name) in BARS.iter().enumerate() {
            let speed = i as u16 + 1;
            let done = (tick * speed).min(FRAMES) * WIDTH / FRAMES;
            push_cha(&mut frame, 0);
            push_el(&mut frame, 0);
            frame.extend_from_slice(format!("{name:>6} ").as_bytes());
            frame.extend_from_slice("█".repeat(done as usize).as_bytes());
            frame.extend_from_slice("░".repeat((WIDTH - done) as usize).as_bytes());
            frame.push(b'\n');
        }
        out.write_all(&frame)?;
        out.flush()?;
        sleep(Duration::from_millis(50));
    }
    Ok(())
}
