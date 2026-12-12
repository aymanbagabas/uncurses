//! Inline viewport demo using the uncurses backend.
//!
//! Run with `cargo run --example ratatui_inline`. Renders a small inline
//! widget anchored at the cursor (no alternate screen, scrollback
//! preserved) and exits on the next key press. Exercises the backend's
//! inline-viewport support: `get_cursor_position` anchoring,
//! `append_lines` scrolling, `insert_before`, and absolute output coordinates.
//!
//! The app requests the pixel size of a cell after Ratatui places the
//! viewport. It waits for the report or uses a fallback after a short deadline.

use std::io;
use std::time::{Duration, Instant};

use ratatui::layout::Rect;
use ratatui::widgets::{Block, Borders, Paragraph, Widget};
use ratatui::{TerminalOptions, Viewport};
use uncurses::event::Event;

const INLINE_HEIGHT: u16 = 3;

fn main() -> io::Result<()> {
    let mut backend = uncurses_ratatui::UncursesBackend::stdio()?;
    backend.init()?;
    let mut terminal = ratatui::Terminal::with_options(
        backend,
        TerminalOptions {
            viewport: Viewport::Inline(INLINE_HEIGHT),
        },
    )?;
    let result = run(&mut terminal);
    let restore = terminal.backend_mut().restore();
    result.and(restore)
}

fn run(terminal: &mut uncurses_ratatui::DefaultTerminal) -> io::Result<()> {
    let backend = terminal.backend_mut();
    backend.request_cell_pixel_size()?;
    let deadline = Instant::now() + Duration::from_millis(300);
    let mut exit_requested = false;
    let mut cell_size = None;
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        if !backend.poll_event(Some(remaining))? {
            break;
        }
        match backend.try_read_event()? {
            Some(Event::KeyPress(_)) => exit_requested = true,
            Some(Event::CellPixelSize(size)) => {
                cell_size = Some(size);
                break;
            }
            _ => {}
        }
    }
    if exit_requested {
        return Ok(());
    }
    let cell_label = match cell_size {
        Some(size) => format!("Cell size: {}x{} pixels", size.width, size.height),
        None => String::from("Cell size unknown"),
    };

    terminal.insert_before(1, |buffer| {
        Paragraph::new("Inline Ratatui example").render(buffer.area, buffer);
    })?;

    loop {
        terminal.draw(|frame| {
            let area: Rect = frame.area();
            let block = Block::default().title(" inline ").borders(Borders::ALL);
            frame.render_widget(
                Paragraph::new(format!("{cell_label}. Press any key to exit.")).block(block),
                area,
            );
        })?;
        let events = terminal.backend_mut();
        if events.poll_event(None)?
            && let Some(ev) = events.try_read_event()?
            && let Event::KeyPress(_) = ev
        {
            break;
        }
    }

    Ok(())
}
