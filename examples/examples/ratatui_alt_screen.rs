//! Switch between the alternate screen and the main screen.
//!
//! Run with `cargo run --example ratatui_alt_screen`. Press `a` to toggle the
//! alternate screen and `q` to quit. `restore` leaves the alternate screen if
//! the program quits while it is active.

use std::io;

use ratatui::text::Line;
use ratatui::widgets::{Block, Paragraph};
use uncurses::event::{Event, KeyCode};

fn main() -> io::Result<()> {
    let mut backend = uncurses_ratatui::UncursesBackend::stdio()?;
    backend.init()?;
    backend.enter_alt_screen()?;
    let mut terminal = ratatui::Terminal::new(backend)?;
    let result = run(&mut terminal);
    let restore = terminal.backend_mut().restore();
    result.and(restore)
}

fn run(terminal: &mut uncurses_ratatui::DefaultTerminal) -> io::Result<()> {
    let mut alt_screen = true;
    loop {
        let title = if alt_screen {
            "Alternate screen"
        } else {
            "Main screen"
        };
        terminal.draw(|frame| {
            let text = Line::from("Press 'a' to switch screens, 'q' to quit");
            frame.render_widget(
                Paragraph::new(text).block(Block::bordered().title(title)),
                frame.area(),
            );
        })?;
        let backend = terminal.backend_mut();
        if backend.poll_event(None)?
            && let Some(Event::KeyPress(key)) = backend.try_read_event()?
        {
            match key.code {
                KeyCode::Char('q') => return Ok(()),
                KeyCode::Char('a') if !key.repeat => {
                    if alt_screen {
                        backend.leave_alt_screen()?;
                    } else {
                        backend.enter_alt_screen()?;
                    }
                    alt_screen = !alt_screen;
                    // The other screen holds different cells, so repaint all of it.
                    terminal.clear()?;
                }
                _ => {}
            }
        }
    }
}
