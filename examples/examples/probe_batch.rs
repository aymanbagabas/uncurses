//! Batch core and application-specific probes under one DA1 terminator.
//!
//! `MyProbe` combines the core probe with a custom cursor probe, and
//! `MyCapabilities` routes each reply to the matching record.
//!
//! Run with `cargo run -p examples --example probe_batch` in a terminal.
//! Add `-- --replay` to use deterministic replies without a terminal.

use std::io::{self, Write};
use std::time::Duration;

use uncurses::event::Event;
use uncurses::layout::Position;
use uncurses::probe::{self, Record, Terminator};
use uncurses::program::{self, Program};
use uncurses::screen::Screen;
use uncurses::terminal::{EnvList, Stdin, Stdout};

mod cursor {
    use std::io::{self, Write};

    use uncurses::ansi::ctrl::REQUEST_PRIMARY_DA;
    use uncurses::ansi::status::REQUEST_CURSOR_POSITION;
    use uncurses::event::Event;
    use uncurses::layout::Position;
    use uncurses::probe::{self, Record, Terminator};
    use uncurses::terminal::Env;

    pub struct Probe {
        pub position: bool,
    }

    impl Probe {
        pub fn new(_env: &dyn Env) -> Self {
            Self { position: false }
        }
    }

    impl probe::Probe for Probe {
        type Capabilities = Capabilities;

        fn query_capabilities<W: Write>(
            &self,
            writer: &mut W,
            terminator: Terminator,
        ) -> io::Result<Capabilities> {
            if self.position {
                writer.write_all(REQUEST_CURSOR_POSITION)?;
            }
            if terminator == Terminator::PrimaryDa {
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

    impl Record for Capabilities {
        fn record(&mut self, event: &Event) {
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

/// The application's batch: the core queries, then the cursor query.
struct MyProbe {
    core: program::Probe,
    cursor: cursor::Probe,
}

impl probe::Probe for MyProbe {
    type Capabilities = MyCapabilities;

    fn query_capabilities<W: Write>(
        &self,
        writer: &mut W,
        terminator: Terminator,
    ) -> io::Result<MyCapabilities> {
        let core = self.core.query_capabilities(writer, Terminator::Omit)?;
        let cursor = self.cursor.query_capabilities(writer, terminator)?;
        Ok(MyCapabilities {
            core,
            cursor,
            width_requested: self.core.eaw_width,
            expected_reports: usize::from(self.core.eaw_width) + usize::from(self.cursor.position),
            reports: Vec::new(),
            open: true,
        })
    }
}

/// The records for `MyProbe`, with the routing for its cursor reports.
struct MyCapabilities {
    core: program::Capabilities,
    cursor: cursor::Capabilities,
    width_requested: bool,
    expected_reports: usize,
    reports: Vec<Event>,
    open: bool,
}

impl Record for MyCapabilities {
    fn record(&mut self, event: &Event) {
        match event {
            // Cursor reports carry no request ID. Hold them until DA1 shows
            // whether each request received exactly one report.
            Event::CursorPosition { .. } if self.open => self.reports.push(event.clone()),
            Event::PrimaryDeviceAttributes(_) if self.open => {
                self.open = false;
                let reports = std::mem::take(&mut self.reports);
                // A missing or extra report makes the request order unreliable,
                // so both measurements stay unknown.
                if reports.len() == self.expected_reports {
                    let mut reports = reports.iter();
                    if self.width_requested
                        && let Some(report) = reports.next()
                    {
                        self.core.record(report);
                    }
                    for report in reports {
                        self.cursor.record(report);
                    }
                }
                self.core.record(event);
                self.cursor.record(event);
            }
            _ => {
                self.core.record(event);
                self.cursor.record(event);
            }
        }
    }
}

fn replay() -> io::Result<()> {
    let env = EnvList::new();
    let mut core = program::Probe::new(&env);
    core.eaw_width = true;
    let mut cursor = cursor::Probe::new(&env);
    cursor.position = true;
    let my_probe = MyProbe { core, cursor };
    let mut screen = Screen::new(Vec::new(), (80, 24));
    let mut caps = probe::Probe::query_capabilities(&my_probe, &mut screen, Terminator::PrimaryDa)?;
    screen.flush()?;
    let terminators = screen
        .writer()
        .windows(3)
        .filter(|s| *s == b"\x1b[c")
        .count();
    let events = [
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
    for event in &events {
        caps.record(event);
    }
    let cursor_reports = events
        .iter()
        .filter(|event| matches!(event, Event::CursorPosition { .. }))
        .count();
    if terminators != 1
        || cursor_reports != 2
        || caps.core.eaw_width() != Some(2)
        || caps.cursor.position != Some(Position::new(0, 2))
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
    println!("Core ambiguous width: {:?}", caps.core.eaw_width());
    println!("Extra cursor position: {:?}", caps.cursor.position);
    Ok(())
}

fn query(program: &mut Program<Stdin, Stdout>) -> io::Result<MyCapabilities> {
    let mut core = program::Probe::new(program.env());
    core.eaw_width = program.screen().size().width >= 3;
    let mut cursor = cursor::Probe::new(program.env());
    cursor.position = true;
    let my_probe = MyProbe { core, cursor };
    let caps = program.query_capabilities(&my_probe, Duration::from_millis(300))?;
    if my_probe.core.eaw_width {
        // The width measurement erases its cells and leaves the cursor at
        // column zero.
        let screen = program.screen_mut();
        if let Some(position) = screen.tracked_cursor() {
            screen.set_tracked_cursor(Position::new(0, position.y));
        }
        screen.invalidate();
    }
    program.apply_defaults(&caps.core)?;
    Ok(caps)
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
    let caps = result?;
    finish?;
    println!("Core ambiguous width: {:?}", caps.core.eaw_width());
    println!("Extra cursor position: {:?}", caps.cursor.position);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mismatched_cursor_replies_leave_measurements_unknown() {
        let env = EnvList::new();
        let mut core = program::Probe::new(&env);
        core.eaw_width = true;
        let mut cursor = cursor::Probe::new(&env);
        cursor.position = true;
        let my_probe = MyProbe { core, cursor };
        for reply_count in [1, 3] {
            let mut writer = Vec::new();
            let mut caps =
                probe::Probe::query_capabilities(&my_probe, &mut writer, Terminator::PrimaryDa)
                    .unwrap();
            for _ in 0..reply_count {
                caps.record(&Event::CursorPosition {
                    position: Position::new(1, 0),
                    page: 0,
                });
            }
            caps.record(&Event::PrimaryDeviceAttributes(vec![Some(62)]));
            assert_eq!(caps.core.eaw_width(), None);
            assert_eq!(caps.cursor.position, None);
        }
    }
}
