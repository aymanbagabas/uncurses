//! Batch core and application-specific probes under one DA1 terminator.
//!
//! Run with `cargo run -p examples --example probe_batch` in a terminal.
//! Add `-- --replay` to use deterministic replies without a terminal.

use std::io::{self, Write};
use std::time::{Duration, Instant};

use uncurses::ansi::kitty::KittyKeyboardFlags;
use uncurses::event::{Event, KeyCode};
use uncurses::layout::Position;
use uncurses::probe::{Capabilities, Probe};
use uncurses::program::{Program, StdioProgram};
use uncurses::screen::Screen;
use uncurses::terminal::EnvList;

mod cursor {
    use std::io::{self, Write};

    use uncurses::ansi::ctrl::REQUEST_PRIMARY_DA;
    use uncurses::ansi::status::REQUEST_CURSOR_POSITION;
    use uncurses::event::Event;
    use uncurses::layout::Position;
    use uncurses::terminal::Env;

    pub struct Probe {
        pub position: bool,
    }

    impl Probe {
        pub fn new(_env: &dyn Env) -> Self {
            Self { position: false }
        }

        pub fn query_capabilities<W: Write>(
            &self,
            writer: &mut W,
            terminator: bool,
        ) -> io::Result<Capabilities> {
            if self.position {
                writer.write_all(REQUEST_CURSOR_POSITION)?;
            }
            if terminator {
                writer.write_all(REQUEST_PRIMARY_DA)?;
            }
            Ok(Capabilities {
                position: None,
                pending: self.position,
            })
        }
    }

    pub struct Capabilities {
        pub position: Option<Position>,
        pending: bool,
    }

    impl Capabilities {
        pub fn record(&mut self, event: &Event) {
            match event {
                Event::CursorPosition { position, .. } if self.pending => {
                    self.position = Some(*position);
                    self.pending = false;
                }
                Event::PrimaryDeviceAttributes(_) => self.pending = false,
                _ => {}
            }
        }
    }
}

fn record_replies(
    events: &[Event],
    core: &mut Capabilities,
    extra: &mut cursor::Capabilities,
    width_requested: bool,
    cursor_count: usize,
) {
    let complete = events
        .iter()
        .filter(|event| matches!(event, Event::CursorPosition { .. }))
        .count()
        == cursor_count;
    let mut cursor_reports = 0;
    for event in events {
        if matches!(event, Event::CursorPosition { .. }) {
            if !complete {
                continue;
            }
            if width_requested && cursor_reports == 0 {
                core.record(event);
            } else {
                extra.record(event);
            }
            cursor_reports += 1;
        } else {
            core.record(event);
            extra.record(event);
        }
    }
}

fn replay() -> io::Result<()> {
    let env = EnvList::new();
    let mut core_probe = Probe::new(&env);
    core_probe.kitty_png = std::num::NonZeroU32::new(71);
    core_probe.eaw_width = true;
    let mut extra_probe = cursor::Probe::new(&env);
    extra_probe.position = true;
    let mut screen = Screen::new(Vec::new(), (80, 24));
    let mut core = core_probe.query_capabilities(&mut screen, false)?;
    let mut extra = extra_probe.query_capabilities(&mut screen, true)?;
    screen.flush()?;
    let terminators = screen
        .writer()
        .windows(3)
        .filter(|s| *s == b"\x1b[c")
        .count();
    // A keyboard reply alone keeps the text fallback. This replay never
    // writes graphics to a user's terminal.
    core.record(&Event::KittyKeyboardEnhancements(
        KittyKeyboardFlags::empty(),
    ));
    assert!(core.kitty_png().is_none());
    let events = [
        Event::KittyGraphics {
            options: vec![("i".to_owned(), "71".to_owned())],
            payload: b"OK".to_vec(),
        },
        Event::CursorPosition {
            position: Position::new(2, 2),
            page: 0,
        },
        Event::CursorPosition {
            position: Position::new(0, 2),
            page: 0,
        },
        Event::PrimaryDeviceAttributes(vec![Some(62)]),
    ];
    record_replies(&events, &mut core, &mut extra, core_probe.eaw_width, 2);
    let cursor_reports = events
        .iter()
        .filter(|event| matches!(event, Event::CursorPosition { .. }))
        .count();
    if terminators != 1
        || cursor_reports != 2
        || core.eaw_width() != Some(2)
        || extra.position != Some(Position::new(0, 2))
    {
        return Err(io::Error::other(
            "batch replies did not reach their domains",
        ));
    }
    let png = core.kitty_png().expect("the PNG query was answered");
    // Forward the caller's PNG directly. Use a sink for this framing demo.
    png.write(&mut io::sink(), b"\x89PNG\r\n\x1a\n")?;
    println!("DA1 requests: {terminators}");
    println!(
        "Core keyboard query: {}",
        screen.writer().windows(4).any(|s| s == b"\x1b[?u")
    );
    println!("Cursor reports: {cursor_reports}");
    println!("Core ambiguous width: {:?}", core.eaw_width());
    println!("Extra cursor position: {:?}", extra.position);
    Ok(())
}

fn query(program: &mut StdioProgram) -> io::Result<(Capabilities, cursor::Capabilities)> {
    let mut core_probe = Probe::new(program.env());
    core_probe.kitty_png = std::num::NonZeroU32::new(71);
    core_probe.eaw_width = program.screen().size().width >= 3;
    let mut extra_probe = cursor::Probe::new(program.env());
    extra_probe.position = true;
    let cursor_count = usize::from(core_probe.eaw_width) + usize::from(extra_probe.position);
    let screen = program.screen_mut();
    let mut core = core_probe.query_capabilities(screen, false)?;
    let mut extra = extra_probe.query_capabilities(screen, true)?;
    if core_probe.eaw_width {
        if let Some(position) = screen.tracked_cursor() {
            screen.set_tracked_cursor(Position::new(0, position.y));
        }
        screen.invalidate();
    }
    screen.flush()?;
    let deadline = Instant::now() + Duration::from_millis(300);
    let mut replies = Vec::new();
    let mut input = Vec::new();
    let result = (|| {
        'wait: while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            if !program.poll_event(Some(remaining))? {
                break;
            }
            while let Some(event) = program.try_read_event()? {
                match &event {
                    Event::PrimaryDeviceAttributes(_) => {
                        replies.push(event);
                        break 'wait;
                    }
                    Event::KeyPress(key)
                        if replies.len() < cursor_count && key.code == KeyCode::F(3) => {}
                    Event::CursorPosition { .. } => replies.push(event),
                    _ => {
                        core.record(&event);
                        extra.record(&event);
                        input.push(event);
                    }
                }
            }
        }
        record_replies(
            &replies,
            &mut core,
            &mut extra,
            core_probe.eaw_width,
            cursor_count,
        );
        program.apply_defaults(&core)?;
        program.adopt_keyboard(&core, KittyKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES)?;
        Ok::<_, io::Error>(())
    })();
    for event in input.into_iter().rev() {
        program.unread_event(event);
    }
    result?;
    Ok((core, extra))
}

fn main() -> io::Result<()> {
    if std::env::args().any(|arg| arg == "--replay") {
        return replay();
    }
    let mut program = Program::stdio()?;
    let result = (|| {
        program.init()?;
        program.enter_alt_screen()?;
        query(&mut program)
    })();
    let finish = program.finish();
    let (core, extra) = result?;
    finish?;
    println!(
        "Cursor-preserving PNG display: {}",
        core.kitty_png().is_some()
    );
    println!("Core ambiguous width: {:?}", core.eaw_width());
    println!("Extra cursor position: {:?}", extra.position);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mismatched_cursor_replies_leave_measurements_unknown() {
        let env = EnvList::new();
        let mut core_probe = Probe::new(&env);
        core_probe.eaw_width = true;
        let mut extra_probe = cursor::Probe::new(&env);
        extra_probe.position = true;
        for reply_count in [1, 3] {
            let mut writer = Vec::new();
            let mut core = core_probe.query_capabilities(&mut writer, false).unwrap();
            let mut extra = extra_probe.query_capabilities(&mut writer, true).unwrap();
            let mut events = vec![
                Event::CursorPosition {
                    position: Position::new(1, 0),
                    page: 0,
                };
                reply_count
            ];
            events.push(Event::PrimaryDeviceAttributes(vec![Some(62)]));
            record_replies(&events, &mut core, &mut extra, true, 2);
            assert_eq!(core.eaw_width(), None);
            assert_eq!(extra.position, None);
        }
    }
}
