//! Inline viewport demo using the uncurses backend.
//!
//! Run with `cargo run --example ratatui_inline`. Renders a small inline
//! widget anchored at the cursor (no alternate screen, scrollback
//! preserved) and exits on the next key press. Exercises the backend's
//! inline-viewport support: `get_cursor_position` anchoring,
//! `append_lines` scrolling, `insert_before`, and absolute output coordinates.
//!
//! It also queries capabilities in the order that the backend needs. Ratatui
//! asks for the cursor position when it builds an inline terminal and when a
//! draw finds a new size. The backend takes the first cursor report it reads,
//! so this demo skips the capability batch's cursor-based width probe.
//! It queries after the terminal exists and waits before the first draw.

use std::io::{self, Write};
use std::time::{Duration, Instant};

use ratatui::layout::Rect;
use ratatui::widgets::{Block, Borders, Paragraph, Widget};
use ratatui::{TerminalOptions, Viewport};
use uncurses::event::Event;
use uncurses_ratatui::Probe;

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
    let mut probe = Probe::new(backend.terminal().env());
    probe.terminal_name = true;
    let mut caps = probe.query_capabilities(backend, true)?;
    backend.flush()?;
    let deadline = Instant::now() + Duration::from_millis(300);
    let mut exit_requested = false;
    'wait: while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        if !backend.poll_event(Some(remaining))? {
            break;
        }
        while let Some(event) = backend.try_read_event()? {
            if matches!(event, Event::KeyPress(_)) {
                exit_requested = true;
            }
            caps.record(&event);
            if matches!(event, Event::PrimaryDeviceAttributes(_)) {
                break 'wait;
            }
        }
    }
    if exit_requested {
        return Ok(());
    }
    let name = caps
        .terminal_name()
        .unwrap_or("unknown terminal")
        .to_owned();

    terminal.insert_before(1, |buffer| {
        Paragraph::new("Ratatui cells, uncurses ANSI output.").render(buffer.area, buffer);
    })?;

    loop {
        terminal.draw(|frame| {
            let area: Rect = frame.area();
            let block = Block::default().title(" inline ").borders(Borders::ALL);
            frame.render_widget(
                Paragraph::new(format!("Inline viewport on {name}. Press any key to exit."))
                    .block(block),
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
