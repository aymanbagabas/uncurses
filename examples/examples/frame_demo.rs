//! Render a `renderer::Canvas` straight to the terminal.
//!
//! The top of the window is a moving truecolor plasma, one pen per cell; the
//! bottom is a log that grows by a line every few frames; the last row
//! reports what each frame cost. The canvas writes only what changed: the
//! plasma's colors, the log entries,
//! and the status digits that moved.
//!
//! Setup and teardown use typed sequences from [`uncurses::ansi`], gathered
//! into one write each with [`Sink::emit`]. A guard writes the teardown on
//! every exit, including a panic.
//!
//! Run with `cargo run --example frame_demo`. It runs for a few seconds and
//! needs no raw mode.

use std::io::Write;
use std::thread::sleep;
use std::time::{Duration, Instant};

use uncurses::ansi::emit::Sink;
use uncurses::ansi::mode::{Mode, ResetModes, SetModes};
use uncurses::color::Color;
use uncurses::renderer::{Canvas, Glyph, Pen, Renderer};
use uncurses::style::Style;
use uncurses::terminal::Terminal;

const FRAMES: u32 = 240;

/// Resets the pen, leaves the alt screen, and shows the cursor when
/// dropped.
struct Restore;

impl Drop for Restore {
    fn drop(&mut self) {
        // The canvas leaves the terminal with the pen of its last change;
        // an error can end the program before it hands the pen back.
        let mut teardown = b"\x1b[m".to_vec();
        teardown.emit((
            SetModes(&[Mode::CURSOR_VISIBLE]),
            ResetModes(&[Mode::ALT_SCREEN_SAVE_CURSOR]),
        ));
        let mut out = std::io::stdout();
        let _ = out.write_all(&teardown).and_then(|()| out.flush());
    }
}

fn main() -> std::io::Result<()> {
    let size = Terminal::stdio().get_window_size().unwrap_or_default();
    let (width, height) = (size.col.max(20), size.row.max(8));
    let mut out = std::io::stdout();

    let mut setup = Vec::new();
    setup.emit((
        SetModes(&[Mode::ALT_SCREEN_SAVE_CURSOR]),
        ResetModes(&[Mode::CURSOR_VISIBLE]),
    ));
    out.write_all(&setup)?;
    let _restore = Restore;

    run(&mut out, width, height)
}

fn run(out: &mut impl Write, width: u16, height: u16) -> std::io::Result<()> {
    let mut canvas = Canvas::new(width, height);
    let mut renderer = Renderer::new();
    let plasma_rows = height / 2;
    let log_rows = height - plasma_rows - 1;
    let log_pen = canvas.pen(&Style::new().fg(Color::BrightBlack));
    let status_pen = canvas.pen(&Style::new().reverse());
    let mut log: Vec<String> = Vec::new();
    let mut frame = Vec::with_capacity(1 << 16);
    let (mut last_bytes, mut last_time) = (0, Duration::ZERO);

    for tick in 0..FRAMES {
        let t = tick as f32 * 0.08;
        for y in 0..plasma_rows {
            for x in 0..width {
                let (fx, fy) = (f32::from(x) * 0.08, f32::from(y) * 0.2);
                let v = (fx + t).sin() + (fy - t).cos() + ((fx + fy) * 0.5 + t).sin();
                let hue = (v * 60.0 + t * 40.0).rem_euclid(360.0);
                let pen = Pen::inline(&Style::new().bg(Color::hsl(hue, 0.8, 0.45))).unwrap();
                canvas.put(x, y, Glyph::SPACE, pen);
            }
        }

        if tick % 6 == 0 {
            log.push(format!(
                "{:>5} | frame {tick:>3} wrote {last_bytes:>6} bytes in {:>5} us",
                log.len(),
                last_time.as_micros(),
            ));
        }
        let shown = log.len().saturating_sub(usize::from(log_rows));
        for (row, line) in (plasma_rows..).zip(&log[shown..]) {
            canvas.fill(0, row, width, Glyph::SPACE, Pen::DEFAULT);
            canvas.put_str(0, row, line, log_pen);
        }

        let status =
            format!(" renderer::Canvas  {width}x{height}  frame {tick:>3}  {last_bytes:>6} B ");
        canvas.fill(0, height - 1, width, Glyph::SPACE, status_pen);
        canvas.put_str(0, height - 1, &status, status_pen);

        frame.clear();
        let start = Instant::now();
        renderer.render(&mut canvas, &mut frame);
        last_time = start.elapsed();
        last_bytes = frame.len();
        out.write_all(&frame)?;
        out.flush()?;
        sleep(Duration::from_millis(16));
    }
    // Hand the terminal back with the default pen.
    frame.clear();
    renderer.reset_pen(&mut frame);
    out.write_all(&frame)?;
    out.flush()
}
