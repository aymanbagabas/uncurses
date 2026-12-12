//! Port of ratatui's `minimal` example using the uncurses backend.
//!
//! Run with `cargo run --example ratatui_minimal`. Renders a single string
//! and exits on the next key press.

use std::io;

use uncurses::event::Event;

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
    loop {
        terminal.draw(|frame| frame.render_widget("Hello World!", frame.area()))?;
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
