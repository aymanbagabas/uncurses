//! Apply terminal modes through the Ratatui backend, then pause and resume.
//!
//! Run with `cargo run --example ratatui_modes`. The backend sets a title,
//! the Kitty keyboard flags, mouse and focus reports, a cursor style, a
//! progress report, a cursor color, and two palette colors. It requests the
//! background color and enables synchronized output when the terminal reports
//! support.
//!
//! Keys:
//! - `p` pauses the session for two seconds, then resumes it.
//! - `Ctrl+Z` suspends the process on Unix. Run `fg` to continue.
//! - `q` quits. `restore` resets every mode that the backend applied.

use std::io;
use std::time::Duration;

use ratatui::text::Line;
use ratatui::widgets::{Block, Paragraph};
use uncurses::ansi::mode::{Mode, ModeSetting};
use uncurses::color::Color;
use uncurses::event::Event;
use uncurses_ratatui::{
    CursorShape, DefaultTerminal, KittyKeyboardFlags, MouseTracking, ProgressState,
};

fn main() -> io::Result<()> {
    let mut backend = uncurses_ratatui::UncursesBackend::stdio()?;
    backend.init()?;
    backend.enter_alt_screen()?;
    let mut terminal = ratatui::Terminal::new(backend)?;
    let result = setup(&mut terminal).and_then(|()| run(&mut terminal));
    let restore = terminal.backend_mut().restore();
    result.and(restore)
}

fn setup(terminal: &mut DefaultTerminal) -> io::Result<()> {
    let backend = terminal.backend_mut();
    backend.set_title("uncurses modes")?;
    backend.set_kitty_keyboard(Some(KittyKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES))?;
    backend.enable_mouse(MouseTracking::MOTION)?;
    backend.enable_focus_events()?;
    backend.set_cursor_style(CursorShape::Bar, true)?;
    backend.set_progress_state(ProgressState::Indeterminate)?;
    backend.set_cursor_color(Color::Rgb(0xff, 0x5f, 0x87))?;
    backend.set_palette_colors(&[
        (1, Color::Rgb(0xe0, 0x6c, 0x75)),
        (4, Color::Rgb(0x61, 0xaf, 0xef)),
    ])?;
    backend.request_background_color()?;
    backend.request_mode(Mode::SYNCHRONIZED_OUTPUT)
}

fn run(terminal: &mut DefaultTerminal) -> io::Result<()> {
    let mut last = String::from("(none)");
    loop {
        let synchronized = terminal.backend().synchronized_output();
        terminal.draw(|frame| {
            let text = vec![
                Line::from("p: pause for 2s   Ctrl+Z: suspend   q: quit"),
                Line::from(if synchronized {
                    "Synchronized output: on"
                } else {
                    "Synchronized output: off"
                }),
                Line::from(format!("Last event: {last}")),
            ];
            frame.render_widget(
                Paragraph::new(text).block(Block::bordered().title("Modes")),
                frame.area(),
            );
        })?;
        if !terminal.backend().poll_event(None)? {
            continue;
        }
        let Some(event) = terminal.backend().try_read_event()? else {
            continue;
        };
        match &event {
            Event::KeyPress(key) if key.matches("q") => return Ok(()),
            Event::ModeReport {
                mode: Mode::SYNCHRONIZED_OUTPUT,
                setting: ModeSetting::Set | ModeSetting::Reset,
            } => {
                terminal.backend_mut().set_synchronized_output(true);
                last = format!("{event:?}");
            }
            Event::KeyPress(key) if key.matches("p") && !key.repeat => {
                terminal.backend_mut().pause()?;
                println!("Paused. The terminal is in its normal state for 2 seconds.");
                std::thread::sleep(Duration::from_secs(2));
                terminal.backend_mut().resume()?;
                // Other output can change the screen, so repaint all of it.
                terminal.clear()?;
                last = String::from("resumed after pause");
            }
            #[cfg(unix)]
            Event::KeyPress(key) if key.matches("ctrl+z") => {
                terminal.backend_mut().suspend()?;
                terminal.backend_mut().resume()?;
                terminal.clear()?;
                last = String::from("resumed after suspend");
            }
            _ => last = format!("{event:?}"),
        }
    }
}
