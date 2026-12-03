//! Batch core and application-specific probes under one DA1 terminator.
//!
//! Run with `cargo run -p examples --example probe_batch` in a terminal.
//! Add `-- --replay` to use deterministic replies without a terminal.

use std::io::{self, Write};
use std::time::{Duration, Instant};

use uncurses::event::{Event, KeyCode};
use uncurses::layout::Position;
use uncurses::program::{Capabilities, Probe, Program};
use uncurses::screen::Screen;
use uncurses::terminal::{EnvList, Stdin, Stdout};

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

fn record_reply(
    event: &Event,
    core: &mut Capabilities,
    extra: &mut cursor::Capabilities,
    width_requested: bool,
    cursor_reports: &mut usize,
) {
    if matches!(event, Event::CursorPosition { .. }) {
        *cursor_reports += 1;
        if width_requested && *cursor_reports == 1 {
            core.record(event);
        } else {
            extra.record(event);
        }
    } else {
        core.record(event);
        extra.record(event);
    }
}

fn replay() -> io::Result<()> {
    let env = EnvList::new();
    let mut core_probe = Probe::new(&env);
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
    let mut cursor_reports = 0;
    for event in [
        Event::CursorPosition {
            position: Position::new(2, 2),
            page: 0,
        },
        Event::CursorPosition {
            position: Position::new(0, 2),
            page: 0,
        },
        Event::PrimaryDeviceAttributes(vec![Some(62)]),
    ] {
        record_reply(
            &event,
            &mut core,
            &mut extra,
            core_probe.eaw_width,
            &mut cursor_reports,
        );
    }
    if terminators != 1
        || cursor_reports != 2
        || core.eaw_width() != Some(2)
        || extra.position != Some(Position::new(0, 2))
    {
        return Err(io::Error::other(
            "batch replies did not reach their domains",
        ));
    }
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

fn query(program: &mut Program<Stdin, Stdout>) -> io::Result<(Capabilities, cursor::Capabilities)> {
    let mut core_probe = Probe::new(program.env());
    core_probe.eaw_width = program.screen().size().width >= 3;
    let mut extra_probe = cursor::Probe::new(program.env());
    extra_probe.position = true;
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
    let mut cursor_reports = 0;
    let mut input = Vec::new();
    let result = (|| {
        'wait: while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            if !program.poll_event(Some(remaining))? {
                break;
            }
            while let Some(event) = program.try_read_event()? {
                record_reply(
                    &event,
                    &mut core,
                    &mut extra,
                    core_probe.eaw_width,
                    &mut cursor_reports,
                );
                match event {
                    Event::PrimaryDeviceAttributes(_) => break 'wait,
                    Event::KeyPress(ref key) if key.code == KeyCode::F(3) => {}
                    Event::CursorPosition { .. } => {}
                    _ => input.push(event),
                }
            }
        }
        program.apply_defaults(&core)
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
    println!("Core ambiguous width: {:?}", core.eaw_width());
    println!("Extra cursor position: {:?}", extra.position);
    Ok(())
}
