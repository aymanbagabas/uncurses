//! Port of ratatui's `hello-world` example using the uncurses backend.
//!
//! Run with `cargo run --example ratatui_hello_world`. Displays a greeting
//! and exits when `q` is pressed.

use std::io;
use std::time::Duration;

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
        terminal.draw(|frame| {
            frame.render_widget("Hello World! (press 'q' to quit)", frame.area());
        })?;
        let backend = terminal.backend();
        if let Some(ev) = backend.read_event_timeout(Duration::from_millis(250))?
            && let Event::KeyPress(key) = ev
            && key.matches_any(["q", "ctrl+c"])
        {
            break;
        }
    }

    Ok(())
}
