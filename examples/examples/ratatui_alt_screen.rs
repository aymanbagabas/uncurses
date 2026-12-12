//! Switch between a three-line inline view and a fullscreen view.
//!
//! Run with `cargo run --example ratatui_alt_screen`. Press `a` to toggle the
//! view and `q` to quit. The fullscreen view uses the alternate screen.

use std::io;

use ratatui::widgets::{Block, Paragraph};
use ratatui::{TerminalOptions, Viewport};
use uncurses::event::Event;
use uncurses_ratatui::{DefaultTerminal, UncursesBackend};

fn main() -> io::Result<()> {
    let mut fullscreen = false;
    loop {
        let mut backend = UncursesBackend::stdio()?;
        backend.init()?;
        let viewport = if fullscreen {
            backend.enter_alt_screen()?;
            Viewport::Fullscreen
        } else {
            Viewport::Inline(3)
        };
        let mut terminal = ratatui::Terminal::with_options(backend, TerminalOptions { viewport })?;
        let result = run(&mut terminal, fullscreen);
        let restore = terminal.backend_mut().restore();
        let switch = result.and_then(|switch| restore.map(|()| switch))?;
        if !switch {
            return Ok(());
        }
        // A new terminal gives Ratatui fresh buffers for the next viewport.
        fullscreen = !fullscreen;
    }
}

fn run(terminal: &mut DefaultTerminal, fullscreen: bool) -> io::Result<bool> {
    loop {
        terminal.draw(|frame| {
            let area = frame.area();
            let view = if fullscreen { "Fullscreen" } else { "Inline" };
            let title = format!("{view} ({}x{})", area.width, area.height);
            frame.render_widget(
                Paragraph::new("Press 'a' to switch views, 'q' to quit")
                    .block(Block::bordered().title(title)),
                area,
            );
        })?;
        let Event::KeyPress(key) = terminal.backend_mut().read_event()? else {
            continue;
        };
        if key.matches("q") {
            return Ok(false);
        }
        if key.matches("a") && !key.repeat {
            if !fullscreen {
                // Remove the inline panel before the main screen returns later.
                let origin = terminal.get_frame().area().as_position();
                terminal.clear()?;
                terminal.set_cursor_position(origin)?;
            }
            return Ok(true);
        }
    }
}
