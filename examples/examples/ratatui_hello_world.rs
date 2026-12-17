//! Port of ratatui's `hello-world` example using the uncurses backend.
//!
//! Run with `cargo run --example ratatui_hello_world`. Displays a greeting
//! and exits when `q` is pressed.

use std::io;
use std::time::Duration;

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
        let events = terminal.backend();
        if events.poll_event(Some(Duration::from_millis(250)))?
            && let Some(ev) = events.try_read_event()?
            && ev
                .as_key_press()
                .is_some_and(|key| key.is_char('q') || key.is_ctrl('c'))
        {
            break;
        }
    }

    Ok(())
}
