//! Two-view demo: choose a task, then watch a progress bar fill.
//!
//! View 1: pick from a list with `j`/`k` (or arrows), confirm with `Enter`.
//! View 2: progress bar fills, then auto-exits after a 3-second countdown.
//! `q`, `Esc`, or `Ctrl-C` exits at any time.
//!
//! The bar is also reported to the terminal with `OSC 9;4`
//! ([`Program::set_progress_state`]), so terminals that support it show the
//! same progress in the taskbar or tab. [`Program::finish`] takes it back
//! down, so nothing is left behind on exit.
//!
//! Inline screen: each renderer paints into a [`Painter`] and reports
//! the number of rows it wanted to use, and the screen is resized to
//! match. The screen height is *always* the current frame's height —
//! never the terminal window.

use std::time::{Duration, Instant};

use uncurses::buffer::{Bounded, SurfaceMut};
use uncurses::color::Color;
use uncurses::event::{Event, KeyCode, KeyModifiers};
use uncurses::program::{Program, ProgressState};
use uncurses::style::Style;
use uncurses::terminal::{Stdin, Stdout};
use uncurses::text::{Painter, TextSurface};

const CHOICES: &[&str] = &[
    "Plant carrots",
    "Go to the market",
    "Read something",
    "See friends",
];

const BAR_WIDTH: u16 = 50;
const TICK: Duration = Duration::from_secs(1);
const FRAME: Duration = Duration::from_micros(16_667);

#[derive(Default)]
struct State {
    choice: usize,
    chosen: bool,
    progress: f32,
    loaded: bool,
    ticks: u32,
}

struct App {
    program: Program<Stdin, Stdout>,
    state: State,
    term_cols: u16,
}

impl App {
    fn start() -> std::io::Result<Self> {
        let mut program = Program::stdio()?;
        program.init()?;
        let term_cols = program.screen().width();
        let state = State {
            ticks: 10,
            ..Default::default()
        };
        // Start at a single row; the first redraw will grow the screen to
        // match the first frame's measured height.
        program.screen_mut().resize((term_cols, 1));
        program.hide_cursor()?;

        Ok(Self {
            program,
            state,
            term_cols,
        })
    }

    fn render(&mut self) -> std::io::Result<()> {
        fit_and_redraw(&mut self.program, &self.state, self.term_cols);
        self.program.screen_mut().render()
    }

    fn run(&mut self) -> std::io::Result<()> {
        let mut next_tick = Instant::now() + TICK;
        let mut next_frame = Instant::now() + FRAME;

        self.render()?;

        'running: loop {
            let now = Instant::now();
            let next = if self.state.chosen && !self.state.loaded {
                next_frame.min(next_tick)
            } else {
                next_tick
            };
            let timeout = next.saturating_duration_since(now);

            let mut dirty = false;
            if self.program.poll_event(Some(timeout))? {
                while let Some(ev) = self.program.try_read_event()? {
                    match ev {
                        Event::KeyPress(key)
                            if matches!(key.code(), KeyCode::Char('q') | KeyCode::Escape)
                                && key.modifiers().is_empty() =>
                        {
                            break 'running;
                        }
                        Event::KeyPress(key)
                            if key.code() == KeyCode::Char('c')
                                && key.modifiers().contains(KeyModifiers::CTRL) =>
                        {
                            break 'running;
                        }
                        Event::KeyPress(key) if !self.state.chosen => match key.code() {
                            KeyCode::Char('j') | KeyCode::Down
                                if self.state.choice + 1 < CHOICES.len() =>
                            {
                                self.state.choice += 1;
                                dirty = true;
                            }
                            KeyCode::Char('k') | KeyCode::Up if self.state.choice > 0 => {
                                self.state.choice -= 1;
                                dirty = true;
                            }
                            KeyCode::Enter => {
                                self.state.chosen = true;
                                self.state.progress = 0.0;
                                self.program.set_progress_state(ProgressState::Normal(0))?;
                                next_frame = Instant::now() + FRAME;
                                dirty = true;
                            }
                            _ => {}
                        },
                        Event::Resize(ws) => {
                            self.term_cols = ws.col;
                            dirty = true;
                        }
                        _ => {}
                    }
                }
            }

            let now = Instant::now();
            if self.state.chosen && !self.state.loaded && now >= next_frame {
                next_frame += FRAME;
                if next_frame < now {
                    next_frame = now + FRAME;
                }
                self.state.progress = (self.state.progress + 0.01).min(1.0);
                // Mirror the on-screen bar into the terminal's taskbar/tab.
                let pct = (self.state.progress * 100.0).round() as u8;
                self.program
                    .set_progress_state(ProgressState::Normal(pct))?;
                if self.state.progress >= 1.0 {
                    self.state.loaded = true;
                    self.state.ticks = 3;
                    next_tick = now + TICK;
                }
                dirty = true;
            }
            if now >= next_tick {
                next_tick += TICK;
                if next_tick < now {
                    next_tick = now + TICK;
                }
                // Tick fires for the choice-screen countdown, and again after
                // loading completes (exit countdown).
                if !self.state.chosen || self.state.loaded {
                    if self.state.ticks == 0 {
                        break 'running;
                    } else {
                        self.state.ticks -= 1;
                    }
                    dirty = true;
                }
            }

            if dirty {
                self.render()?;
            }
        }

        // Bye: "Bye!" on row 1 plus a trailing blank row so the prompt
        // returns on its own line below the message.
        self.program.screen_mut().resize((self.term_cols, 3));
        self.program.screen_mut().clear();
        self.program
            .screen_mut()
            .set_str((2, 1), "Bye!", uncurses::style::Style::default());
        self.program.screen_mut().render()?;

        Ok(())
    }

    fn stop(self) -> std::io::Result<()> {
        self.program.finish()
    }
}

fn main() -> std::io::Result<()> {
    let mut app = App::start()?;
    let result = app.run();
    app.stop()?;
    result
}

/// Paint the current frame and size the screen to the rows it used.
///
/// Each renderer tracks its own intended row count independent of any
/// clipping, so a too-small initial buffer simply triggers a resize and
/// a single repaint.
fn fit_and_redraw(program: &mut Program<Stdin, Stdout>, s: &State, cols: u16) {
    program.screen_mut().clear();
    let needed = paint(program, s);
    if program.screen().width() != cols || program.screen().height() != needed {
        program.screen_mut().resize((cols, needed));
        program.screen_mut().clear();
        paint(program, s);
    }
}

fn paint(program: &mut Program<Stdin, Stdout>, s: &State) -> u16 {
    if s.chosen {
        draw_chosen(program, s)
    } else {
        draw_choices(program, s)
    }
}

/// SGR escape sequence for `style`, suitable for embedding in a string
/// painted through a [`Painter`] (which interprets inline `CSI ... m`). The
/// default [`TextSurface::set_str`] would draw the escape literally.
fn sgr(style: &Style) -> String {
    // `Style`'s `Display` emits the SGR opener (these styles carry no link).
    style.to_string()
}

/// SGR reset (`ESC [ m`) — restores [`Style::default()`] for following cells.
const RESET: &str = "\x1b[m";

fn draw_choices(program: &mut Program<Stdin, Stdout>, s: &State) -> u16 {
    let subtle = sgr(&Style::default().fg(Color::BrightBlack));
    let checkbox = sgr(&Style::default().fg(Color::Cyan).bold());
    let ticks_st = sgr(&Style::default().fg(Color::Yellow).bold());

    // Paint through a Painter so the inline SGR sequences in the strings
    // below are interpreted instead of drawn literally.
    let mut p = Painter::new(program.screen_mut());
    let mut last = 0u16;
    let mut y = 1u16;
    p.set_str((2, y), "What to do today?", None);
    last = last.max(y);
    y += 2;

    for (i, choice) in CHOICES.iter().enumerate() {
        let row = y + i as u16;
        let line = if i == s.choice {
            format!("{checkbox}[x] {choice}{RESET}")
        } else {
            format!("{subtle}[ ] {choice}{RESET}")
        };
        p.set_str((2, row), &line, None);
        last = last.max(row);
    }

    y += CHOICES.len() as u16 + 1;
    let line = format!("Program quits in {ticks_st}{}{RESET} seconds", s.ticks);
    p.set_str((2, y), &line, None);
    last = last.max(y);

    y += 2;
    let line = format!("{subtle}j/k or up/down: select  •  enter: choose  •  q: quit{RESET}");
    p.set_str((2, y), &line, None);
    last = last.max(y);

    last + 1
}

fn draw_chosen(program: &mut Program<Stdin, Stdout>, s: &State) -> u16 {
    let keyword = sgr(&Style::default().fg(Color::BrightMagenta).bold());
    let ticks_st = sgr(&Style::default().fg(Color::Yellow).bold());
    let bar_st = sgr(&Style::default().fg(Color::BrightGreen));
    let empty_st = sgr(&Style::default().fg(Color::BrightBlack));

    let (head, deps): (&str, [&str; 2]) = match s.choice {
        0 => ("Carrot planting?", ["libgarden", "vegeutils"]),
        1 => ("A trip to the market?", ["marketkit", "libshopping"]),
        2 => ("Reading time?", ["a library", "an actual one"]),
        _ => (
            "It's always good to see friends.",
            ["social-skills", "conversationutils"],
        ),
    };

    let mut p = Painter::new(program.screen_mut());
    let mut last = 0u16;
    let mut y = 1u16;
    p.set_str((2, y), head, None);
    last = last.max(y);
    y += 2;

    let line = format!(
        "Need {keyword}{}{RESET} and {keyword}{}{RESET}...",
        deps[0], deps[1]
    );
    p.set_str((2, y), &line, None);
    last = last.max(y);
    y += 2;

    let label = if s.loaded { "Done." } else { "Downloading..." };
    p.set_str((2, y), label, None);
    last = last.max(y);
    y += 1;

    let filled = (BAR_WIDTH as f32 * s.progress).round() as u16;
    let filled_str = "█".repeat(filled as usize);
    let empty_str = "░".repeat((BAR_WIDTH - filled) as usize);
    let pct = format!(" {:>3.0}%", s.progress * 100.0);
    let bar = format!("{bar_st}{filled_str}{empty_st}{empty_str}{RESET}{pct}");
    p.set_str((2, y), &bar, None);
    last = last.max(y);

    if s.loaded {
        y += 2;
        let line = format!("Exiting in {ticks_st}{}{RESET} seconds", s.ticks);
        p.set_str((2, y), &line, None);
        last = last.max(y);
    }

    last + 1
}
