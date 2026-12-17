//! Switch between a three-line inline view and a fullscreen view at runtime.
//!
//! Run with `cargo run --example ratatui_alt_screen`. Press `a` to toggle the
//! view and `q` to quit. The fullscreen view uses the alternate screen.

use std::io;

use ratatui::widgets::{Block, Paragraph};
use ratatui::{Terminal, TerminalOptions, Viewport};
use uncurses::event::Event;
use uncurses::terminal::{Stdin, Stdout};
use uncurses_ratatui::UncursesBackend;

fn main() -> io::Result<()> {
    let mut backend = UncursesBackend::stdio()?;
    backend.init()?;
    let result = run(&mut backend);
    backend.restore().and(result)
}

fn run(backend: &mut UncursesBackend<Stdin, Stdout>) -> io::Result<()> {
    let mut fullscreen = false;
    loop {
        // A Ratatui terminal keeps its viewport, so each view gets a new one.
        let (name, viewport) = match fullscreen {
            true => ("Fullscreen", Viewport::Fullscreen),
            false => ("Inline", Viewport::Inline(3)),
        };
        let mut terminal = Terminal::with_options(&mut *backend, TerminalOptions { viewport })?;
        loop {
            terminal.draw(|frame| {
                let area = frame.area();
                let title = format!("{name} ({}x{})", area.width, area.height);
                let text = Paragraph::new("Press 'a' to switch views, 'q' to quit");
                frame.render_widget(text.block(Block::bordered().title(title)), area);
            })?;
            let Event::KeyPress(key) = terminal.backend().read_event()? else {
                continue;
            };
            if key.is_char('q') || key.is_ctrl('c') {
                return Ok(());
            }
            if key.is_char('a') && !key.repeat {
                break;
            }
        }
        if fullscreen {
            terminal.backend_mut().leave_alt_screen()?;
        } else {
            // Remove the inline panel before the main screen returns later.
            let origin = terminal.get_frame().area().as_position();
            terminal.clear()?;
            terminal.set_cursor_position(origin)?;
            terminal.backend_mut().enter_alt_screen()?;
        }
        fullscreen = !fullscreen;
    }
}
