//! Query the terminal and print its answers.
//!
//! Demonstrates the request/reply model: write request bytes from the
//! `ansi` module to the terminal output, then read the matching reply
//! [`Event`] values back through an `EventSource`. The Primary Device
//! Attributes reply is conventionally sent last, so it marks the end of
//! the answers.
//! Apply Backarrow-mode replies to configure the source's legacy key decoding.
//!
//! Run with `cargo run --example query`. A terminal that does not support
//! a given query simply never answers it, so the program gives up after a
//! short deadline.
//! Add `-- --extended` to request DECXCPR instead of standard CPR.

use std::io::{self, Write};
use std::time::{Duration, Instant};

use uncurses::ansi::color::REQUEST_BACKGROUND_COLOR;
use uncurses::ansi::ctrl::REQUEST_PRIMARY_DA;
use uncurses::ansi::cursor::{
    write_request_cursor_position, write_request_extended_cursor_position,
};
use uncurses::ansi::mode::Mode;
use uncurses::ansi::status::write_decrqss;
use uncurses::ansi::winop::{
    REQUEST_CELL_PIXEL_SIZE, REQUEST_WINDOW_PIXEL_SIZE, op, write_window_op,
};
use uncurses::event::{Event, EventSource, SettingReport};
use uncurses::terminal::{Stdin, Stdout, Terminal};

fn main() -> io::Result<()> {
    // Raw mode so the replies arrive as bytes we can read, not echoed text.
    let mut term = Terminal::stdio();
    term.make_raw()?;
    let result = query(&term);
    let restore = term.restore();
    let lines = result?;
    restore?;

    if lines.is_empty() {
        println!("no replies (the terminal may not support these queries)");
    } else {
        for line in lines {
            println!("{line}");
        }
    }
    Ok(())
}

fn query(term: &Terminal<Stdin, Stdout>) -> io::Result<Vec<String>> {
    let mut out = term.output();
    let mut events = EventSource::new(term.input())?;

    // Fire the requests. Primary DA goes last: its reply terminates the
    // batch, so seeing it means every earlier answer has already arrived.
    out.write_all(REQUEST_BACKGROUND_COLOR)?;
    if std::env::args().any(|arg| arg == "--extended") {
        write_request_extended_cursor_position(&mut out)?;
    } else {
        write_request_cursor_position(&mut out)?;
    }
    Mode::BACKARROW_KEY.request(&mut out)?;
    write_window_op(&mut out, op::REQUEST_TEXT_AREA_SIZE, &[])?;
    out.write_all(REQUEST_WINDOW_PIXEL_SIZE)?;
    out.write_all(REQUEST_CELL_PIXEL_SIZE)?;
    write_decrqss(&mut out, "m")?;
    out.write_all(REQUEST_PRIMARY_DA)?;
    out.flush()?;

    let mut lines = Vec::new();
    // A failed size query only makes the estimate unavailable.
    if let Some(size) = term
        .get_window_size()
        .ok()
        .and_then(|size| size.estimated_cell_pixel_size())
    {
        lines.push(format!("estimated cell size: {size} pixels"));
    } else {
        lines.push("estimated cell size: unavailable".to_string());
    }
    let deadline = Instant::now() + Duration::from_millis(300);
    'wait: loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() || !events.poll(Some(remaining))? {
            break;
        }
        while let Some(ev) = events.try_read() {
            match ev {
                Event::SettingReport(SettingReport::Sgr(sgr)) => {
                    lines.push(format!("SGR parameters: {:?}", sgr.params));
                    lines.push(format!("text style: {:?}", sgr.style()));
                }
                Event::BackgroundColor(c) => lines.push(format!("background color: {c:?}")),
                Event::CursorPosition { position, page } => {
                    let mut line =
                        format!("cursor position: column {}, row {}", position.x, position.y);
                    if page != 0 {
                        line.push_str(&format!(", page {page}"));
                    }
                    lines.push(line);
                }
                Event::WindowCellSize(size) => {
                    lines.push(format!(
                        "window size: {} columns x {} rows",
                        size.width, size.height
                    ));
                }
                Event::WindowPixelSize(size) => {
                    lines.push(format!("window size: {size} pixels"));
                }
                Event::CellPixelSize(size) => {
                    lines.push(format!("cell size: {size} pixels"));
                }
                Event::ModeReport { mode, setting } if mode == Mode::BACKARROW_KEY => {
                    if setting.is_recognized() {
                        events.set_backspace_mode(setting.is_set());
                    }
                    lines.push(format!(
                        "backspace mode: {} (report: {setting:?})",
                        events.backspace_mode()
                    ));
                }
                Event::PrimaryDeviceAttributes(attrs) => {
                    lines.push(format!("device attributes: {attrs:?}"));
                    break 'wait; // the terminating reply: we are done
                }
                // A real app would handle keys, resizes, and so on here; the
                // reply events are just more variants in the same stream.
                _ => {}
            }
        }
    }

    Ok(lines)
}
