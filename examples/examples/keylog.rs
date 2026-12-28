//! Comprehensive event logger.
//!
//! Run with `cargo run --example keylog`. Runs in *inline* mode (no alt
//! screen): a one-line status bar at the bottom of the screen tracks the
//! latest event, and every input event is inserted above the screen via
//! [`Screen::insert_above`], so the full event history scrolls naturally
//! into the terminal's scrollback.
//!
//! Demonstrates the full breadth of input events the source can produce: keys
//! (with modifiers, location, repeat, release), mouse move / clicks / wheel,
//! bracketed paste, focus changes, and window resizes. Each line uses the
//! `Display` form of the event payload.
//! Kitty keyboard preferences enable distinct modified keys, repeats, and
//! releases after the terminal answers the capability query.
//! A Win32 key-down record with count three produces one press and two repeats.
//!
//! Press `q` or Ctrl-C to exit. On Unix, Ctrl-Z suspends the process and
//! it resumes cleanly with `fg`.

use std::io::Write;
use uncurses::ansi::kitty::KittyKeyboardFlags;
use uncurses::ansi::mode::Mode;
use uncurses::buffer::{Bounded, SurfaceMut};
use uncurses::event::{Event, Key};
use uncurses::probe::{Probe as _, Record, Terminator};
use uncurses::program::{MouseTracking, Probe, Program, ProgramOptions};
use uncurses::terminal::{Terminal, TtyInput, TtyOutput};
use uncurses::text::TextSurface;

fn format_key(kind: &str, key: &Key) -> String {
    let mut line = format!(
        "{kind} {} location={}",
        key.to_string().escape_debug(),
        key.location
    );
    if let Some(text) = &key.text {
        line += &format!(" text=\"{}\"", text.escape_debug());
    }
    line
}

/// Formats an input event for the log. Terminal replies return `None`.
fn format_event(ev: &Event) -> Option<String> {
    Some(match ev {
        Event::KeyPress(k) if k.repeat => format_key("repeat", k),
        Event::KeyPress(k) => format_key("press", k),
        Event::KeyRelease(k) => format_key("release", k),
        Event::MouseClick(m) => format!("click {} {m}", m.button),
        Event::MouseRelease(m) => format!("mouserelease {} {m}", m.button),
        Event::MouseWheel(m) => format!("wheel {} {m}", m.button),
        Event::MouseMove(m) => format!("move {m}"),
        Event::Resize(ws) => format!("resize {}x{}", ws.col, ws.row),
        Event::FocusIn => "focusin".into(),
        Event::FocusOut => "focusout".into(),
        Event::PasteStart => "pastestart".into(),
        Event::PasteChunk(bytes) => format!(
            "paste \"{}\"",
            String::from_utf8_lossy(bytes).escape_debug()
        ),
        Event::PasteEnd { complete } => format!("pasteend complete={complete}"),
        _ => return None,
    })
}

fn redraw(program: &mut Program<TtyInput, TtyOutput>, last: &str) -> std::io::Result<()> {
    program.screen_mut().clear();
    let w = program.screen().width();
    let header = "keylog — press q or Ctrl-C to quit. Type, click, drag, paste, resize.";
    program
        .screen_mut()
        .set_str((0, 0), &truncate(header, w), uncurses::style::Style::new());
    let line = format!("last: {}", last);
    program
        .screen_mut()
        .set_str((0, 1), &truncate(&line, w), uncurses::style::Style::new());
    Ok(())
}

fn truncate(s: &str, width: u16) -> String {
    let max = width as usize;
    if s.chars().count() <= max {
        s.to_string()
    } else {
        s.chars().take(max).collect()
    }
}

/// Event-logger app. Runs inline (no alt screen) on the controlling
/// tty. `start` enters raw mode and configures the inline status area,
/// `run` logs every event into the scrollback, and `stop` restores the
/// terminal. On Unix, Ctrl-Z suspends and resumes cleanly.
struct App {
    program: Program<TtyInput, TtyOutput>,
    last: String,
}

impl App {
    fn start() -> std::io::Result<Self> {
        // Enable motion mouse tracking (for drag) and focus reporting so the
        // log shows the full breadth of events.
        let mut program = Program::with_options(
            Terminal::open()?,
            ProgramOptions {
                mouse: Some(MouseTracking::MOTION),
                ..ProgramOptions::default()
            },
        )?;
        program.init()?;
        program.enable_focus_events()?;
        program.hide_cursor()?;
        // Inline status area is two rows tall; insert_above scrolls events
        // into the scrollback above it.
        let cols = program.screen().width();
        program.screen_mut().resize((cols, 2));
        Ok(Self {
            program,
            last: String::from("(waiting for input)"),
        })
    }

    fn render(&mut self) -> std::io::Result<()> {
        redraw(&mut self.program, &self.last)?;
        self.program.screen_mut().render()
    }

    fn run(&mut self) -> std::io::Result<()> {
        let mut probe = Probe::new(self.program.env());
        probe.kitty_keyboard = true;
        probe.modes = vec![
            Mode::SYNCHRONIZED_OUTPUT,
            Mode::UNICODE_CORE,
            Mode::IN_BAND_RESIZE,
        ];
        let mut reports =
            probe.query_capabilities(self.program.screen_mut(), Terminator::PrimaryDa)?;
        self.program.screen_mut().flush()?;
        let mut keyboard_preference_applied = false;
        self.render()?;

        loop {
            let ev = self.program.read_event()?;
            reports.record(&ev);
            let batch_complete = matches!(ev, Event::PrimaryDeviceAttributes(_));
            if !keyboard_preference_applied && reports.kitty_keyboard().is_some() {
                self.program.set_kitty_keyboard(Some(
                    KittyKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES
                        | KittyKeyboardFlags::REPORT_EVENT_TYPES,
                ))?;
                keyboard_preference_applied = true;
            }
            if batch_complete {
                self.program.apply_defaults(&reports)?;
            }
            match &ev {
                Event::KeyPress(k) if k.matches_any(["q", "ctrl+c"]) => break,
                #[cfg(unix)]
                Event::KeyPress(k) if !k.repeat && k.matches("ctrl+z") => {
                    self.program.suspend()?;
                    self.program.resume()?;
                    self.last = String::from("(resumed)");
                    self.render()?;
                    continue;
                }
                Event::Resize(_) => {
                    self.program.autoresize()?;
                }
                _ => {}
            }

            if let Some(line) = format_event(&ev) {
                self.program.screen_mut().insert_above(&line)?;
                self.last = line;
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
