//! A scrolling Ratatui log drawn through the backend's canvas.
//!
//! [`UncursesBackend::set_canvas`](uncurses_ratatui::UncursesBackend::set_canvas)
//! keeps a [`raw::Canvas`](uncurses::raw::Canvas) of what the terminal shows.
//! Each new log line moves every row up by one; Ratatui reports every cell
//! of every row as changed, and the canvas turns that into one scroll inside
//! a scroll region plus the new line.
//!
//! Press any key to exit, or wait ten seconds.

use std::io;
use std::time::{Duration, Instant};

use ratatui::style::{Color, Style};
use ratatui::text::Line;
use ratatui::widgets::{Block, Borders, Paragraph};
use uncurses::event::Event;

fn main() -> io::Result<()> {
    let mut backend = uncurses_ratatui::UncursesBackend::stdio()?;
    backend.init()?;
    backend.enter_alt_screen()?;
    backend.set_canvas(true);
    let mut terminal = ratatui::Terminal::new(backend)?;
    let result = run(&mut terminal);
    let restore = terminal.backend_mut().restore();
    result.and(restore)
}

fn run(terminal: &mut uncurses_ratatui::DefaultTerminal) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut log: Vec<String> = Vec::new();
    while Instant::now() < deadline {
        log.push(format!(
            "{:>5} | GET /api/items/{} 200 in {} ms",
            log.len(),
            log.len() * 37 % 1000,
            log.len() * 7 % 90 + 3
        ));
        terminal.draw(|f| {
            let area = f.area();
            let visible = usize::from(area.height.saturating_sub(2));
            let lines: Vec<Line> = log[log.len().saturating_sub(visible)..]
                .iter()
                .map(|line| Line::styled(line.as_str(), Style::new().fg(Color::Gray)))
                .collect();
            let block = Block::default()
                .title(" canvas-backed log ")
                .borders(Borders::ALL)
                .border_style(Style::new().fg(Color::Cyan));
            f.render_widget(Paragraph::new(lines).block(block), area);
        })?;

        let events = terminal.backend_mut();
        if events.poll_event(Some(Duration::from_millis(50)))?
            && let Some(Event::KeyPress(_)) = events.try_read_event()?
        {
            break;
        }
    }
    Ok(())
}
