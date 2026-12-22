//! Comprehensive event logger.
//!
//! Run with `cargo run --example keylog`. Runs in *inline* mode (no alt
//! screen): a one-line status bar at the bottom of the screen tracks the
//! latest event, and every event is inserted above the screen via
//! [`Screen::insert_above`], so the full event history scrolls naturally
//! into the terminal's scrollback.
//!
//! Demonstrates the full breadth of events the source can produce: keys
//! (with modifiers, repeat, release), mouse move / clicks / wheel,
//! bracketed paste, focus changes, and window resizes.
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
use uncurses::event::{Event, Key, KeyCode, KeyModifiers};
use uncurses::probe::{Probe as _, Record, Terminator};
use uncurses::program::{MouseTracking, Probe, Program, ProgramOptions};
use uncurses::terminal::{Terminal, TtyInput, TtyOutput};
use uncurses::text::TextSurface;

fn format_modifiers(m: KeyModifiers) -> String {
    let mut parts = Vec::new();
    if m.contains(KeyModifiers::CTRL) {
        parts.push("Ctrl");
    }
    if m.contains(KeyModifiers::ALT) {
        parts.push("Alt");
    }
    if m.contains(KeyModifiers::SHIFT) {
        parts.push("Shift");
    }
    if m.contains(KeyModifiers::SUPER) {
        parts.push("Super");
    }
    if m.contains(KeyModifiers::HYPER) {
        parts.push("Hyper");
    }
    if m.contains(KeyModifiers::META) {
        parts.push("Meta");
    }
    if m.contains(KeyModifiers::CAPS_LOCK) {
        parts.push("CapsLock");
    }
    if m.contains(KeyModifiers::NUM_LOCK) {
        parts.push("NumLock");
    }
    parts.join("+")
}

fn format_event(ev: &Event) -> String {
    match ev {
        Event::KeyPress(k) => {
            let mods = format_modifiers(k.modifiers);
            let sep = if mods.is_empty() { "" } else { "+" };
            let kind = if k.repeat { "Repeat" } else { "Key   " };
            format!(
                "{} {}{}{:?}  location={:?}  text={:?}",
                kind, mods, sep, k.code, k.location, k.text
            )
        }
        Event::KeyRelease(k) => format!("Up    {:?}  location={:?}", k.code, k.location),
        Event::MouseClick(m) => {
            format!("Click {:?} @ ({}, {})", m.button, m.x, m.y)
        }
        Event::MouseRelease(m) => {
            format!("MUp   {:?} @ ({}, {})", m.button, m.x, m.y)
        }
        Event::MouseWheel(m) => {
            format!("Wheel {:?} @ ({}, {})", m.button, m.x, m.y)
        }
        Event::MouseMove(m) => format!("Move  @ ({}, {})", m.x, m.y),
        Event::Resize(ws) => format!("Resize {}x{}", ws.col, ws.row),
        Event::FocusIn => "FocusIn".to_string(),
        Event::FocusOut => "FocusOut".to_string(),
        Event::PasteChunk(bytes) => format!(
            "PasteChunk ({} bytes): {:?}",
            bytes.len(),
            String::from_utf8_lossy(bytes)
        ),
        other => format!("Other {:?}", other),
    }
}

fn redraw(program: &mut Program<TtyInput, TtyOutput>, last: &str) -> std::io::Result<()> {
    program.screen_mut().clear();
    let w = program.screen().width();
    let header = "keylog — press q or Ctrl-C to quit. Type, click, drag, paste, resize.";
    program.screen_mut().set_str(
        (0, 0),
        &truncate(header, w),
        uncurses::style::Style::default(),
    );
    let line = format!("last: {}", last);
    program.screen_mut().set_str(
        (0, 1),
        &truncate(&line, w),
        uncurses::style::Style::default(),
    );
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
                Event::KeyPress(Key {
                    code: KeyCode::Char('q'),
                    modifiers,
                    ..
                }) if modifiers.is_empty() => break,
                Event::KeyPress(Key {
                    code: KeyCode::Char('c'),
                    modifiers,
                    ..
                }) if modifiers.contains(KeyModifiers::CTRL) => break,
                #[cfg(unix)]
                Event::KeyPress(Key {
                    code: KeyCode::Char('z'),
                    modifiers,
                    repeat: false,
                    ..
                }) if modifiers.contains(KeyModifiers::CTRL) => {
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

            let line = format_event(&ev);
            self.program.screen_mut().insert_above(&line)?;
            self.last = line;
            self.render()?;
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
