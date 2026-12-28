---
title: "Custom probes"
weight: 7
---

A local probe can share the terminal writer and the reply wait with core probes.
Each probe owns its query choices. Each record owns its replies.
The `uncurses::probe::Probe` and `uncurses::probe::Record` traits connect them.
This current-source example measures how far a space moves the cursor.
It batches that measurement with the core ambiguous-width measurement.

## Define a local module

The constructor captures `TERM` by value from the supplied environment.
The explicit `space_width` field selects the measurement.
For `TERM=dumb`, this example leaves the measurement unknown.
The `query_capabilities` method sends the selected query.
`Terminator::PrimaryDa` appends DA1, and `Terminator::Omit` leaves the batch open.
The caller owns the flush.

Use `Probe::new(env)` to capture the environment and select useful domain queries.
Keep cursor measurements explicit because they change screen content.

The selected query order is: space measurement, then optional DA1.
The measurement writes `CR`, a space, CPR, `CR`, and `ECH 1`.
It erases the first cell and leaves the cursor at column zero.
Use a blank row with room for the space and the cursor advance.

```rust
mod local {
    use std::io::{self, Write};
    use uncurses::ansi::ctrl::REQUEST_PRIMARY_DA;
    use uncurses::event::Event;
    use uncurses::probe::{self, Record, Terminator};
    use uncurses::terminal::Env;

    pub struct Probe {
        pub space_width: bool,
        term: Option<String>,
    }

    #[derive(Default)]
    pub struct Capabilities {
        pub space_width: Option<u16>,
        pending: bool,
    }

    impl Probe {
        pub fn new(env: &dyn Env) -> Self {
            Self { space_width: false, term: env.get("TERM") }
        }

        pub fn measures_space(&self) -> bool {
            self.space_width && self.term.as_deref() != Some("dumb")
        }
    }

    impl probe::Probe for Probe {
        type Capabilities = Capabilities;

        fn query_capabilities<W: Write>(
            &self,
            writer: &mut W,
            terminator: Terminator,
        ) -> io::Result<Capabilities> {
            let pending = self.measures_space();
            if pending {
                writer.write_all(b"\r \x1b[6n\r\x1b[X")?;
            }
            if terminator == Terminator::PrimaryDa {
                writer.write_all(REQUEST_PRIMARY_DA)?;
            }
            Ok(Capabilities { pending, ..Capabilities::default() })
        }
    }

    impl Record for Capabilities {
        fn record(&mut self, event: &Event) {
            match event {
                Event::CursorPosition { position, .. } if self.pending => {
                    self.space_width = Some(position.x);
                    self.pending = false;
                }
                Event::PrimaryDeviceAttributes(_) => self.pending = false,
                _ => {}
            }
        }
    }
}
```

The record accepts only cursor replies that the application assigns to it.
DA1 closes a pending measurement.
The optional value preserves the distinction between an answer and silence.

## Combine the probes and route replies

Append this fragment after the module above to make a complete application.
The `Batch` probe writes the core queries with `Terminator::Omit`, then the local
query with the caller's terminator. Core writes its cursor request first, and the
local probe writes its request second.

The `BatchCapabilities` record holds both records. It sends identified replies to
both. It holds cursor replies until DA1, then assigns them in request order.
The application checks the geometry before it selects either measurement.

```rust
use std::io::{self, Write};
use std::time::Duration;
use uncurses::event::Event;
use uncurses::probe::{self, Record, Terminator};
use uncurses::program::{self, Program};

struct Batch {
    core: program::Probe,
    local: local::Probe,
}

struct BatchCapabilities {
    core: program::Capabilities,
    local: local::Capabilities,
    core_cursor: bool,
    cursor_count: usize,
    cursor_replies: Vec<Event>,
    open: bool,
}

impl probe::Probe for Batch {
    type Capabilities = BatchCapabilities;

    fn query_capabilities<W: Write>(
        &self,
        writer: &mut W,
        terminator: Terminator,
    ) -> io::Result<BatchCapabilities> {
        let core = self.core.query_capabilities(writer, Terminator::Omit)?;
        let local = self.local.query_capabilities(writer, terminator)?;
        Ok(BatchCapabilities {
            core,
            local,
            core_cursor: self.core.eaw_width,
            cursor_count: usize::from(self.core.eaw_width)
                + usize::from(self.local.measures_space()),
            cursor_replies: Vec::new(),
            open: true,
        })
    }
}

impl Record for BatchCapabilities {
    fn record(&mut self, event: &Event) {
        match event {
            Event::CursorPosition { .. } if self.open => self.cursor_replies.push(event.clone()),
            Event::PrimaryDeviceAttributes(_) if self.open => {
                self.open = false;
                let replies = std::mem::take(&mut self.cursor_replies);
                if replies.len() == self.cursor_count {
                    for (index, reply) in replies.iter().enumerate() {
                        if self.core_cursor && index == 0 {
                            self.core.record(reply);
                        } else {
                            self.local.record(reply);
                        }
                    }
                }
                self.core.record(event);
                self.local.record(event);
            }
            _ => {
                self.core.record(event);
                self.local.record(event);
            }
        }
    }
}

fn main() -> io::Result<()> {
    let mut program = Program::stdio()?;
    let result: io::Result<Option<u16>> = (|| {
        program.init()?;
        let mut batch = Batch {
            core: program::Probe::new(program.env()),
            local: local::Probe::new(program.env()),
        };
        let enough_columns = program.screen().size().width >= 3;
        batch.core.eaw_width = enough_columns;
        batch.local.space_width = enough_columns;
        let caps = program.query_capabilities(&batch, Duration::from_millis(300))?;
        if batch.core.eaw_width || batch.local.measures_space() {
            let screen = program.screen_mut();
            screen.invalidate();
            screen.invalidate_tracked_cursor();
        }
        program.apply_defaults(&caps.core)?;
        Ok(caps.local.space_width)
    })();
    let finish = program.finish();
    let width = result?;
    finish?;
    println!("Space width: {width:?}");
    Ok(())
}
```

Run this application before the first frame, on a blank row.
`Program::query_capabilities` passes every event that it reads to the record,
through the DA1 reply. Events after DA1 stay in the input queue.
To keep keys, paste, or mouse input from the wait, store those events in the
record and handle them after the call.

The assignment assumes each request receives one reply in order.
The record assigns measurements only when the final count matches the number of requests.
It then passes DA1 to both records.
An incomplete or extra set leaves both measurements unknown.
Missing, late, or stray CPR has no request identity.
Treat measurements as unknown whenever that assumption fails.
A timeout stops collection but leaves terminal requests active.
DA1 gives this application a startup boundary; multiplexers can deliver identified replies later.
Continue to record those identified replies in the appropriate domain record.

For domain extensions, use the same structure with typed events.
For example, `uncurses_glyph::Probe::new(env)` captures its environment and enables the `support` query.
It implements `uncurses::probe::Probe` with `uncurses_glyph::Capabilities` as its record.
That record exposes `support() -> Option<&GlyphSupport>`.
The Glyph probe applies Apple Terminal APC safety rules.
Give a domain manager its own record and keep runtime state separately.

For Kitty drag and drop, write the query through
[`uncurses::ansi::drag_drop`](/api/uncurses/ansi/drag_drop/) and collect the typed replies in an application record.
A combined probe and record can include it beside the core and Glyph records.

See [Querying the terminal]({{< relref "querying-the-terminal.md" >}}) for general startup policy.
The executable [`probe_batch` example](https://github.com/aymanbagabas/uncurses/blob/main/examples/examples/probe_batch.rs)
shows the same composition pattern.
Run it with `-- --replay` for deterministic output through an in-memory writer.
