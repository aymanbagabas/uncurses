//! Centered click-counter button.
//!
//! Press `enter` or `space`, or click the button with the mouse, to increment.
//! `q`, `Esc`, or `Ctrl-C` exits.

use uncurses::buffer::{Bounded, SurfaceMut};
use uncurses::color::Color;
use uncurses::event::{Event, Key, MouseButton};
use uncurses::layout::Rect;
use uncurses::program::{MouseTracking, Program, ProgramOptions};
use uncurses::screen::Screen;
use uncurses::style::Style;
use uncurses::terminal::{Stdin, Stdout, Terminal};
use uncurses::text::TextSurface;

/// Click-counter app: owns a self-managing [`Program`] plus its own UI
/// state. `start` enters the alternate screen and enables mouse tracking,
/// `run` drives the event loop, and teardown is handled by
/// [`Program::finish`].
struct App {
    program: Program<Stdin, Stdout>,
    count: u32,
    button_rect: Option<Rect>,
    quit_keys: [Key; 3],
    click_keys: [Key; 2],
}

impl App {
    fn start() -> std::io::Result<Self> {
        // Begin a session and enable plain (click) mouse tracking; the
        // screen picks the best mode and encoding the terminal supports.
        let mut program = Program::with_options(
            Terminal::stdio(),
            ProgramOptions {
                mouse: Some(MouseTracking::empty()),
                ..ProgramOptions::default()
            },
        )?;
        program.init()?;
        program.enter_alt_screen()?;
        program.hide_cursor()?;

        // Parse key bindings once. `Key: FromStr`, and `==` compares on
        // the canonical chord identity — so plain equality is the right
        // operator for keyboard-shortcut matching.
        Ok(Self {
            program,
            count: 0,
            button_rect: None,
            quit_keys: ["q", "esc", "ctrl+c"].map(|s| s.parse().unwrap()),
            click_keys: ["enter", "space"].map(|s| s.parse().unwrap()),
        })
    }

    fn render(&mut self) -> std::io::Result<()> {
        redraw(self.program.screen_mut(), self.count);
        self.button_rect = button_bounds(self.program.screen(), self.count);
        self.program.screen_mut().render()
    }

    fn run(&mut self) -> std::io::Result<()> {
        self.render()?;

        loop {
            let ev = self.program.read_event()?;
            let mut dirty = false;
            match ev {
                Event::KeyPress(ref key) if self.quit_keys.contains(key) => break,
                Event::KeyPress(ref key) if self.click_keys.contains(key) => {
                    self.count = self.count.saturating_add(1);
                    dirty = true;
                }
                Event::MouseClick(m)
                    if m.button == MouseButton::Left
                        && self
                            .button_rect
                            .is_some_and(|rect| rect.contains(m.position())) =>
                {
                    self.count = self.count.saturating_add(1);
                    dirty = true;
                }
                Event::Resize(_) => {
                    self.program.autoresize()?;
                    dirty = true;
                }
                _ => {}
            }
            if dirty {
                self.render()?;
            }
        }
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

fn button_label(count: u32) -> String {
    let label = if count == 0 {
        "Click me!".to_string()
    } else {
        format!("Clicks: {count}")
    };
    format!("[ {label} ]")
}

fn button_bounds(screen: &Screen<Stdout>, count: u32) -> Option<Rect> {
    let w = screen.width();
    let h = screen.height();
    if w < 20 || h < 5 {
        return None;
    }
    let label_w = button_label(count).chars().count() as u16;
    let x = w.saturating_sub(label_w) / 2;
    Some(Rect::new(x, h / 2, label_w, 1))
}

fn redraw(screen: &mut Screen<Stdout>, count: u32) {
    screen.clear();
    let w = screen.width();
    let h = screen.height();
    let Some(bounds) = button_bounds(screen, count) else {
        return;
    };

    let button = Style::default()
        .fg(Color::BrightWhite)
        .bg(Color::Blue)
        .bold();
    screen.set_str(bounds.position(), &button_label(count), button);

    let help = Style::default().fg(Color::BrightBlack);
    let hint = "click / enter / space: increment • q: quit";
    let hint_w = hint.chars().count() as u16;
    let hx = w.saturating_sub(hint_w) / 2;
    screen.set_str((hx, h.saturating_sub(2)), hint, help);
}
