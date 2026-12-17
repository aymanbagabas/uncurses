//! A [`Program`] driven by an async [`EventStream`], all on one tokio task.
//!
//! Before, mixing a rendering [`Program`] with async input meant parking the
//! screen on its own thread and shuffling events through channels (see
//! `async_arcade`). Now [`Program::event_stream`] hands you a real
//! `futures_core::Stream` over the screen's own decoder, so terminal input and
//! any other async work (here: a frame timer) merge in a single
//! `tokio::select!`, and the same task renders. No app-owned helper thread, no channels.
//!
//! The stream yields the same events as [`Program::read_event`], so the loop
//! handles them the same way.
//!
//! Capability discovery is async by nature, so it fits the same loop.
//! [`Probe::query_capabilities`](uncurses::probe::Probe::query_capabilities) sends the queries and
//! returns a record.
//! The loop passes each event to
//! [`Capabilities::record`](uncurses::probe::Capabilities::record), which
//! updates the core results. At the final device attributes reply, the loop
//! calls [`Program::apply_defaults`] and shows the reported terminal name.
//! Input and the frame timer keep running while the terminal answers.
//! If a quit key arrives before the batch completes, the loop drains replies
//! for up to 300 ms before restoring the terminal. Later replies can still
//! reach the shell.
//!
//! Requires the `async` feature (on by default for the examples crate):
//! `cargo run --example async_screen`. Press `q`, `Esc`, or `Ctrl-C` to quit.

use std::io::Write;
use std::time::Duration;

use tokio_stream::StreamExt;

use uncurses::buffer::{Bounded, SurfaceMut};
use uncurses::color::Color;
use uncurses::event::{Event, KeyCode};
use uncurses::probe::Probe;
use uncurses::program::Program;
use uncurses::screen::Screen;
use uncurses::style::Style;
use uncurses::terminal::{Stdin, Stdout};
use uncurses::text::TextSurface;

/// ~60 fps: smooth, and idles cheaply because `select!` only wakes on a tick
/// or a real key, never a busy loop.
const FRAME: Duration = Duration::from_millis(16);
const QUERY_DRAIN_TIMEOUT: Duration = Duration::from_millis(300);

struct Ball {
    x: f32,
    y: f32,
    vx: f32,
    vy: f32,
}

impl Ball {
    /// Advance one frame, bouncing off the walls of a `w`x`h` arena.
    fn step(&mut self, w: u16, h: u16) {
        self.x += self.vx;
        self.y += self.vy;
        if self.x <= 0.0 || self.x >= (w.saturating_sub(1)) as f32 {
            self.vx = -self.vx;
            self.x = self.x.clamp(0.0, (w.saturating_sub(1)) as f32);
        }
        if self.y <= 0.0 || self.y >= (h.saturating_sub(1)) as f32 {
            self.vy = -self.vy;
            self.y = self.y.clamp(0.0, (h.saturating_sub(1)) as f32);
        }
    }
}

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let mut program = Program::stdio()?;
    program.init()?;
    program.enter_alt_screen()?;
    program.hide_cursor()?;

    let result = run(&mut program).await;

    // Always restore the terminal, even if the loop erred.
    let finish = program.finish();
    result.and(finish)
}

async fn run(program: &mut Program<Stdin, Stdout>) -> std::io::Result<()> {
    // The async input stream over the screen's own decoder. Owned, so it does
    // not borrow the screen: render freely while it is live.
    let mut events = program.event_stream();
    let mut ticker = tokio::time::interval(FRAME);
    // The terminal name query needs no cursor report.
    let mut probe = Probe::new(program.env());
    probe.terminal_name = true;
    let mut caps = probe.query_capabilities(program.screen_mut(), true)?;
    program.screen_mut().flush()?;
    let mut batch_complete = false;
    let mut terminal = String::from("(asking)");

    let mut ball = Ball {
        x: 4.0,
        y: 2.0,
        vx: 0.9,
        vy: 0.5,
    };
    let mut frames: u64 = 0;
    let mut last_key = String::from("(none)");

    loop {
        tokio::select! {
            // Terminal input, genuinely async: no reactor block.
            maybe = events.next() => {
                let Some(ev) = maybe else { break };
                let ev = ev?;
                caps.record(&ev);
                if !batch_complete && matches!(ev, Event::PrimaryDeviceAttributes(_)) {
                    batch_complete = true;
                    program.apply_defaults(&caps)?;
                    terminal = caps.terminal_name().unwrap_or("(no name)").to_owned();
                }
                match ev {
                    Event::KeyPress(key)
                        if key.is_char('q')
                            || key.code == KeyCode::Escape
                            || key.is_ctrl('c') =>
                    {
                        if !batch_complete {
                            let drain = async {
                                while let Some(event) = events.next().await {
                                    let event = event?;
                                    caps.record(&event);
                                    if matches!(event, Event::PrimaryDeviceAttributes(_)) {
                                        break;
                                    }
                                }
                                Ok::<(), std::io::Error>(())
                            };
                            if let Ok(result) = tokio::time::timeout(QUERY_DRAIN_TIMEOUT, drain).await {
                                result?;
                            }
                        }
                        break;
                    }
                    Event::KeyPress(ref key) => last_key = key.to_string(),
                    Event::Resize(_) => program.autoresize()?,
                    _ => {}
                }
            }
            // The frame timer, ticking concurrently with input.
            _ = ticker.tick() => {
                ball.step(program.screen().width(), program.screen().height());
                frames += 1;
            }
        }

        draw(program.screen_mut(), &ball, frames, &last_key, &terminal);
        program.screen_mut().render()?;
    }
    Ok(())
}

fn draw(screen: &mut Screen<Stdout>, ball: &Ball, frames: u64, last_key: &str, terminal: &str) {
    screen.clear();
    let w = screen.width();
    let h = screen.height();

    let hud = Style::default().fg(Color::BrightBlack);
    screen.set_str(
        (0, 0),
        &format!("async Screen + EventStream • frame {frames} • last key: {last_key}"),
        hud,
    );
    screen.set_str((0, 1), &format!("terminal: {terminal}"), hud);
    screen.set_str((0, h.saturating_sub(1)), "q / Esc / Ctrl-C: quit", hud);

    if w >= 1 && h >= 1 {
        let bx = ball.x.round().clamp(0.0, (w - 1) as f32) as u16;
        let by = ball.y.round().clamp(0.0, (h - 1) as f32) as u16;
        let dot = Style::default().fg(Color::BrightCyan).bold();
        screen.set_str((bx, by), "●", dot);
    }
}
