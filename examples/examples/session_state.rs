//! Borrow session choices separately from terminal reports.
//!
//! Run with `cargo run -p examples --example session_state`.
//! Press `e` to enable keyboard enhancements and paste, `d` to disable them,
//! `m` to set or reset a mode with `set_mode` and `reset_mode`, `b` to switch
//! buffers, `z` to pause and resume, `r` to request reports, and `q` to exit.
//! The program resets the selected mode on pause and finish, and sets it again
//! on resume.
//! The probe selects resize, Backarrow, Sixel, and Kitty keyboard queries. The screen
//! also shows the mode queries sent and support reported by Primary DA.

use std::io;

use uncurses::ansi::kitty::KittyKeyboardFlags;
use uncurses::ansi::mode::Mode;
use uncurses::buffer::SurfaceMut;
use uncurses::event::{Event, Key, KeyCode, KeyModifiers};
use uncurses::program::{Capabilities, Probe, Program, ProgramOptions};
use uncurses::style::Style;
use uncurses::terminal::{TtyInput, TtyOutput};
use uncurses::text::TextSurface;

/// The mode that `m` sets and resets through the generic helpers.
const TOGGLED: Mode = Mode::SIXEL_CURSOR_RIGHT;

fn run(program: &mut Program<TtyInput, TtyOutput>) -> io::Result<()> {
    program.init_with(ProgramOptions {
        bracketed_paste: true,
        ..ProgramOptions::new()
    })?;
    program.enter_alt_screen()?;
    program.autoresize()?;
    let probe = Probe {
        modes: vec![
            Mode::IN_BAND_RESIZE,
            Mode::BACKARROW_KEY,
            Mode::SIXEL_DISPLAY,
            Mode::SIXEL_CURSOR_RIGHT,
        ],
        kitty_keyboard: true,
        grapheme_clusters: true,
        in_band_resize: true,
        synchronized_output: true,
        ..Probe::new()
    };
    let mut reports = Capabilities::default();
    let mut waiting_for_reports = false;
    loop {
        let selected = program.state();
        let alternate = selected.alt_screen();
        let keyboard = match selected.kitty_keyboard() {
            None => "undecided",
            Some(flags) if flags.is_empty() => "disabled",
            Some(_) => "enabled",
        };
        let lines = [
            "Session state: e enable, d disable, m mode, b buffer, z pause, r reports, q quit"
                .to_owned(),
            format!("buffer: {}", if alternate { "alternate" } else { "normal" }),
            format!("keyboard: {keyboard}"),
            format!("paste choice: {:?}", selected.mode(Mode::BRACKETED_PASTE)),
            format!("{TOGGLED:?} choice: {:?}", selected.mode(TOGGLED)),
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
                "DA1 reports Sixel: {}, clipboard write: {}",
                reports.sixel(),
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
        if reports.record(&event) {
            waiting_for_reports = false;
            program.apply_capabilities(&probe, &reports)?;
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
                code: KeyCode::Char('m'),
                repeat: false,
                ..
            }) => {
                if program.state().mode(TOGGLED) == Some(true) {
                    program.reset_mode(TOGGLED)?;
                } else {
                    program.set_mode(TOGGLED)?;
                }
            }
            Event::KeyPress(Key {
                code: KeyCode::Char('z'),
                repeat: false,
                ..
            }) => {
                program.pause()?;
                program.resume()?;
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
                    reports = probe.query_capabilities(program, &[])?;
                    waiting_for_reports = true;
                }
            }
            Event::Resize(_) => program.autoresize()?,
            _ => {}
        }
    }
}

fn main() -> io::Result<()> {
    let mut program = Program::open()?;
    let result = run(&mut program);
    let cleanup = program.finish();
    result.and(cleanup)?;
    println!("Session closed");
    Ok(())
}
