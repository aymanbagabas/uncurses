//! Draw Ratatui frames while an async stream reads terminal input.
//!
//! Run with `cargo run --example ratatui_async`. The app redraws on a timer
//! and exits when you press `q`.

use std::io;
use std::time::Duration;

use ratatui::widgets::Paragraph;
use tokio_stream::StreamExt;
use uncurses::event::{Event, KeyCode};
use uncurses_ratatui::{DefaultTerminal, UncursesBackend};

#[tokio::main]
async fn main() -> io::Result<()> {
    let mut backend = UncursesBackend::stdio()?;
    backend.init()?;
    backend.enter_alt_screen()?;
    let mut terminal = ratatui::Terminal::new(backend)?;

    let result = run(&mut terminal).await;
    let restore = terminal.backend_mut().restore();
    result.and(restore)
}

async fn run(terminal: &mut DefaultTerminal) -> io::Result<()> {
    let mut events = terminal.backend_mut().event_stream();
    let mut tick = tokio::time::interval(Duration::from_millis(16));
    let mut frames = 0u64;

    loop {
        tokio::select! {
            event = events.next() => {
                let Some(event) = event else {
                    return Ok(());
                };
                if let Event::KeyPress(key) = event?
                    && key.code == KeyCode::Char('q')
                {
                    return Ok(());
                }
            }
            _ = tick.tick() => {
                frames += 1;
                terminal.draw(|frame| {
                    frame.render_widget(
                        Paragraph::new(format!("Async frame {frames}. Press q to quit.")),
                        frame.area(),
                    );
                })?;
            }
        }
    }
}
