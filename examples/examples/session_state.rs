//! Borrow session choices separately from terminal reports.
//!
//! Run with `cargo run -p examples --example session_state`.
//! Press `e` to enable keyboard enhancements and paste, `d` to disable them,
//! `b` to switch buffers, `r` to request reports, and `q` to exit.
//! The probe selects resize, Backarrow, Sixel, and Kitty keyboard queries. The screen
//! also shows the mode queries sent and support reported by Primary DA.

use std::io::{self, Write};

use uncurses::ansi::kitty::KittyKeyboardFlags;
use uncurses::ansi::mode::Mode;
use uncurses::buffer::SurfaceMut;
use uncurses::event::{Event, Key, KeyCode, KeyModifiers};
use uncurses::probe::{Probe as _, Record, Terminator};
use uncurses::program::{Capabilities, Probe, Program, ProgramOptions};
use uncurses::style::Style;
use uncurses::terminal::{Terminal, TtyInput, TtyOutput, is_apple_terminal};
use uncurses::text::TextSurface;

fn run(program: &mut Program<TtyInput, TtyOutput>) -> io::Result<()> {
    program.init()?;
    program.enter_alt_screen()?;
    program.autoresize()?;
    let mut probe = Probe::new(program.env());
    probe.modes = vec![
        Mode::IN_BAND_RESIZE,
        Mode::BACKARROW_KEY,
        Mode::SIXEL_DISPLAY,
        Mode::SIXEL_CURSOR_RIGHT,
    ];
    probe.kitty_keyboard = true;
    let mut reports = Capabilities::default();
    let mut waiting_for_reports = false;
    let apple_terminal = is_apple_terminal(program.env());
    loop {
        let selected = program.state();
        let alternate = selected.alt_screen();
        let keyboard = match selected.kitty_keyboard() {
            None => "undecided",
            Some(flags) if flags.is_empty() => "disabled",
            Some(_) => "enabled",
        };
        let lines = [
            "Session state: e enable, d disable, b buffer, r reports, q quit".to_owned(),
            format!("Apple Terminal: {apple_terminal}"),
            format!("buffer: {}", if alternate { "alternate" } else { "normal" }),
            format!("keyboard: {keyboard}"),
            format!("paste choice: {:?}", selected.mode(Mode::BRACKETED_PASTE)),
            format!("reported keyboard: {:?}", reports.kitty_keyboard()),
            format!("queried modes: {:?}", reports.queried_modes()),
            format!("reported resize: {:?}", reports.mode(Mode::IN_BAND_RESIZE)),
            format!(
                "reported Backarrow: {:?}",
                reports.mode(Mode::BACKARROW_KEY)
            ),
            format!(
                "reported Sixel display: {:?}, cursor right: {:?}",
                reports.mode(Mode::SIXEL_DISPLAY),
                reports.mode(Mode::SIXEL_CURSOR_RIGHT)
            ),
            format!(
                "DA1: {:?}, clipboard write: {}",
                reports.primary_device_attributes(),
                reports.clipboard_write()
            ),
            if waiting_for_reports {
                "reports: waiting for terminal".to_owned()
            } else {
                "reports: press r to query".to_owned()
            },
        ];
        let screen = program.screen_mut();
        screen.clear();
        for (row, line) in lines.iter().enumerate() {
            screen.set_str((0, row as u16), line, Style::default());
        }
        screen.render()?;
        let event = program.read_event()?;
        reports.record(&event);
        if waiting_for_reports && matches!(event, Event::PrimaryDeviceAttributes(_)) {
            waiting_for_reports = false;
            program.apply_defaults(&reports)?;
        }
        match event {
            Event::KeyPress(Key {
                code: KeyCode::Char('q'),
                ..
            }) => return Ok(()),
            Event::KeyPress(Key {
                code: KeyCode::Char('c'),
                modifiers,
                ..
            }) if modifiers.contains(KeyModifiers::CTRL) => return Ok(()),
            Event::KeyPress(Key {
                code: KeyCode::Char('e'),
                ..
            }) => {
                program.set_kitty_keyboard(Some(KittyKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES))?;
                program.enable_bracketed_paste()?;
            }
            Event::KeyPress(Key {
                code: KeyCode::Char('d'),
                ..
            }) => {
                program.set_kitty_keyboard(None)?;
                program.disable_bracketed_paste()?;
            }
            Event::KeyPress(Key {
                code: KeyCode::Char('b'),
                repeat: false,
                ..
            }) => {
                if alternate {
                    program.exit_alt_screen()?;
                    let width = program.screen().size().width;
                    program.screen_mut().resize((width, lines.len() as u16));
                } else {
                    program.enter_alt_screen()?;
                    program.autoresize()?;
                }
            }
            Event::KeyPress(Key {
                code: KeyCode::Char('r'),
                repeat: false,
                ..
            }) => {
                if !waiting_for_reports {
                    reports =
                        probe.query_capabilities(program.screen_mut(), Terminator::PrimaryDa)?;
                    program.screen_mut().flush()?;
                    waiting_for_reports = true;
                }
            }
            Event::Resize(_) => program.autoresize()?,
            _ => {}
        }
    }
}

fn main() -> io::Result<()> {
    let mut program = Program::with_options(
        Terminal::open()?,
        ProgramOptions {
            bracketed_paste: true,
            prefer_grapheme_clusters: true,
            prefer_in_band_resize: true,
            prefer_synchronized_output: true,
            ..ProgramOptions::new()
        },
    )?;
    let result = run(&mut program);
    let cleanup = program.finish();
    result.and(cleanup)?;
    println!("Session closed");
    Ok(())
}
