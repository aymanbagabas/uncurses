---
title: "Querying the terminal"
weight: 6
---

A terminal query writes a request. Its reply arrives as an ordinary `Event`,
beside keyboard and mouse input. Your application owns the wait and its deadline.
The samples on this page target the current checkout.

## Select and send a batch

1. Create `uncurses::program::Probe::new(program.env())`.
2. Select each query that your application needs.
3. Call `program.query_capabilities(&probe, timeout)`.
4. Pass the returned record to `program.apply_defaults(&caps)`.

`Probe::new(env)` captures relevant environment values by value and selects common session queries.
It selects synchronized output, Unicode core, in-band resize, Kitty keyboard, terminal name,
and modifyOtherKeys.
It selects the `RGB` and `Tc` termcap names when environment detection reports a profile below truecolor.
The probe uses environment evidence independently of the program's forced color profile.
Select cursor measurements and color-value queries explicitly.
Clear mode lists or set query flags to `false` to omit requests.

For general discovery, select modes, Kitty keyboard, terminal name, and termcap names.
`termcap: None` selects automatic `RGB` and `Tc` discovery.
`Some(vec![])` skips all termcap queries.
`Some(names)` requests exactly those names, without automatic additions.
For example, `probe.termcap = Some(vec!["RGB".into(), "Tc".into()])` selects two XTGETTCAP requests.
Each explicit name produces one request, including when environment detection reports truecolor.
`terminal_name` selects XTVERSION.
Apple Terminal safety rules skip mode, terminal-name, modifyOtherKeys, and termcap queries.
The [Probe reference](/api/uncurses/program/struct.Probe.html) defines the exact query order.

`Program::query_capabilities` writes the selected queries and a Primary Device Attributes (DA1) request.
It flushes the screen once, then reads events until the DA1 reply or the timeout.
It passes each event that it reads to the record, including the DA1 reply.
Events after DA1 stay in the input queue.
After a timeout, the record holds the replies that arrived.

This complete example sends a startup batch and applies the results:

```rust
use std::time::Duration;
use uncurses::ansi::mode::Mode;
use uncurses::program::{Probe, Program};

fn main() -> std::io::Result<()> {
    let mut program = Program::stdio()?;
    let result = (|| {
        program.init()?;
        let mut probe = Probe::new(program.env());
        probe.modes = vec![
            Mode::SYNCHRONIZED_OUTPUT,
            Mode::UNICODE_CORE,
            Mode::IN_BAND_RESIZE,
        ];
        probe.kitty_keyboard = true;
        probe.terminal_name = true;
        probe.termcap = Some(vec!["RGB".into(), "Tc".into()]);
        let caps = program.query_capabilities(&probe, Duration::from_millis(300))?;
        program.apply_defaults(&caps)?;
        Ok(())
    })();
    let finish = program.finish();
    result.and(finish)
}
```

The record is the collector, so the method consumes the events that it reads.
To keep keys or other events from the wait, define a record that stores them.
[Custom probes]({{< relref "custom-probes.md" >}}) shows a probe and record that
an application defines.

## Collect replies in your own loop

An application that keeps handling events during the wait collects replies itself.
Async applications also use this form.

1. Write the probe through the screen with `uncurses::probe::Probe::query_capabilities`.
2. Pass `Terminator::PrimaryDa` to the final probe to append DA1.
   Pass `Terminator::Omit` to each earlier probe in the batch.
3. Flush the screen once.
4. Pass each event to `Record::record` until DA1 or a deadline.

This complete example preserves keys that arrive during startup:

```rust
use std::io::Write;
use std::time::{Duration, Instant};
use uncurses::event::Event;
use uncurses::probe::{Probe as _, Record, Terminator};
use uncurses::program::{Probe, Program};

fn main() -> std::io::Result<()> {
    let mut program = Program::stdio()?;
    let result = (|| {
        program.init()?;
        let probe = Probe::new(program.env());
        let mut caps = probe.query_capabilities(program.screen_mut(), Terminator::PrimaryDa)?;
        program.screen_mut().flush()?;
        let mut keys = Vec::new();
        let deadline = Instant::now() + Duration::from_millis(300);
        'startup: while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            if !program.poll_event(Some(remaining))? {
                break;
            }
            while let Some(event) = program.try_read_event()? {
                caps.record(&event);
                match event {
                    Event::PrimaryDeviceAttributes(_) => break 'startup,
                    Event::KeyPress(_) | Event::KeyRelease(_) => keys.push(event),
                    _ => {}
                }
            }
        }
        for event in keys.into_iter().rev() {
            program.unread_event(event);
        }
        program.apply_defaults(&caps)?;
        Ok(())
    })();
    let finish = program.finish();
    result.and(finish)
}
```

An application can also retain keys in its own queue.
Handle resize, paste, and other application events during collection, or retain them for the normal loop.
Replay queued events after collection so the startup reader does not read them again.

## Collect and apply replies

`caps.record(&event)` updates the record and returns `()`.
In your own loop, detect DA1, record it, then end startup.
For multiple probes, broadcast DA1 to every record before you end collection.
DA1 closes pending measurements in each record.

Use a deadline even when you request DA1. Some terminals leave queries unanswered.
A DA1 reply is a useful startup boundary, but multiplexers can forward replies in a different order.
Keep identified late replies recordable after startup.
A timeout ends your wait; the terminal can still send the answer.
Unknown values stay unknown. Boolean helpers mean confirmed support.

Call `program.apply_defaults(&caps)?` after collection.
It adopts confirmed features according to `ProgramOptions`:
`prefer_grapheme_clusters`, `prefer_in_band_resize`, and `prefer_synchronized_output`.
These preferences default to `true` with `ProgramOptions::default()`.
`ProgramOptions::new()` sets them to `false`.
They take effect through `apply_defaults` after support replies arrive.
Initialization applies the immediate settings, such as bracketed paste and mouse tracking.
Explicit program mode choices keep their selected values. The options remain unchanged.

The method also applies measured ambiguous width, Backarrow state, and color evidence.
Rewrite existing text after a width policy change.
Domain managers use their own capability records.
For Glyph Protocol discovery, select `uncurses_glyph::Probe::support` and collect its record
beside the core record. See [Custom probes]({{< relref "custom-probes.md" >}}) for the batch pattern.

## Measure width with cursor replies

`Probe::new(env)` sets `eaw_width` to `false`.
Select it explicitly because the measurement changes terminal content and the cursor position.
The core `eaw_width` query measures the ellipsis character.
It writes a carriage return, the ellipsis, a cursor request, another carriage return, and an erase of two cells.
The cursor ends at column zero. Use a blank row before the first frame.
Check that the terminal has at least three columns before you select this query.
A plain writer has byte access; the application supplies geometry and screen bookkeeping.
Invalidate erased content and the tracked cursor after direct cursor changes.

On a blank row, replace the probe setup and query in the first startup example with this fragment:

```rust
let mut probe = Probe::new(program.env());
probe.eaw_width = program.screen().size().width >= 3;
let caps = program.query_capabilities(&probe, Duration::from_millis(300))?;
if probe.eaw_width {
    let screen = program.screen_mut();
    screen.invalidate();
    screen.invalidate_tracked_cursor();
}
```

`Program::query_capabilities` leaves the screen state as the probe leaves it.
Update the tracked cursor and invalidate the screen before the next render.
In your own collection loop, suppress ambiguous F3 events until the cursor reply arrives, as explained below.
Read the result with `caps.eaw_width()`: `Some(1)` or `Some(2)` reports the measured width.
`None` means the measurement is unknown, including when the terminal is too narrow or sends no reply.
Call `program.apply_defaults(&caps)?` before the first frame to adopt the measured width.
The [width example](https://github.com/aymanbagabas/uncurses/blob/main/examples/examples/eaw_width.rs)
contains a complete application.
Run `cargo run -p examples --example eaw_width` on a blank terminal row to print the result.

Cursor reports carry coordinates and a page number. They identify their request through application-controlled order.
Read earlier cursor replies before the batch. Keep later cursor requests outside the collection phase.
When several selected probes request the cursor, use an application counter based on their documented order.
The [custom probe example]({{< relref "custom-probes.md" >}}) routes two requests this way.

A missing, late, or stray cursor report can break that ordering assumption.
Its coordinates alone cannot establish its owner.
Treat the measurement as unknown when ownership is uncertain.
The deadline does not cancel pending reports.

A standard report on row 1 can also spell modified F3.
The decoder emits the F3 key first, then `Event::CursorPosition`.
During a known standard cursor request, suppress that ambiguous F3.
A real modified F3 can have the same bytes and can also be suppressed during this interval.
The examples preserve other keys.

## Ask one question

The `Program::request_*` methods write a request and flush.
Match the reply in your normal event loop.
For example, `request_background_color()` produces `Event::BackgroundColor`.
`request_extended_cursor_position()` requests DECXCPR, whose reply has a distinct wire form.
See the [Program API](/api/uncurses/program/struct.Program.html) for each request and reply.

This complete example collects one background-color reply and preserves keys:

```rust
use std::time::{Duration, Instant};
use uncurses::event::Event;
use uncurses::program::Program;

fn main() -> std::io::Result<()> {
    let mut program = Program::stdio()?;
    let mut background = None;
    let result = (|| {
        program.init()?;
        program.request_background_color()?;
        let mut keys = Vec::new();
        let deadline = Instant::now() + Duration::from_millis(300);
        'wait: while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            if !program.poll_event(Some(remaining))? {
                break;
            }
            while let Some(event) = program.try_read_event()? {
                match event {
                    Event::BackgroundColor(color) => {
                        background = Some(color);
                        break 'wait;
                    }
                    Event::KeyPress(_) | Event::KeyRelease(_) => keys.push(event),
                    _ => {}
                }
            }
        }
        for event in keys.into_iter().rev() {
            program.unread_event(event);
        }
        Ok(())
    })();
    let finish = program.finish();
    result.and(finish)?;
    println!("Background: {background:?}");
    Ok(())
}
```

In an application, retain the result and continue the normal loop before cleanup.
Process other application events during collection, or retain them for that loop.

Cursor replies arrive as `Event::CursorPosition { position, page }`.
The coordinates are zero-based. The page number is one-based, or zero when absent.
`request_cursor_position()` requests standard CPR.
Run `cargo run --example query -- --extended` to try DECXCPR.
Use `set_origin` for a report that answers your `request_origin` call.
The [mouse guide]({{< relref "mouse-input.md#clicks-in-inline-mode" >}})
shows the origin-request counter and the F3 ambiguity.

Store current dimensions in application state.
`WindowCellSize` reports columns and rows.
`WindowPixelSize` reports the text area in pixels.
`CellPixelSize` reports one cell's pixel dimensions.
`Resize` supplies changed dimensions; zero pixel dimensions mean unknown.
Use `program.get_window_size()?` for the operating system's current size.
See [Mouse input]({{< relref "mouse-input.md" >}}) for pixel conversion.
Run `cargo run --example query` to see the size replies your terminal supports.

## Keep domain and runtime state

Set `probe.program_status = true` for OSC 7501 discovery.
Core `Capabilities` records that support. See [Program status]({{< relref "program-status.md" >}}).
`caps.clipboard_write()` reports confirmed clipboard-write support from DA1.
The raw DA1 attributes also remain available for application interpretation.

## Ask for a current setting

DECRQSS reports current settings through `Event::SettingReport`.
Use `uncurses::ansi::status::write_decrqss` to write the request through your chosen writer.
`SettingReport::Sgr(report).style()` converts text attributes into a `Style`.
`SettingReport::CursorStyle` reports the cursor style.
Keep current settings in application state.
Send one DECRQSS at a time when you need to identify an unrecognized-setting reply.
Run `cargo run --example sgr_report` for an output-only conversion example.

This complete example requests the current text attributes with DECRQSS:

```rust
use std::io::Write;
use std::time::{Duration, Instant};
use uncurses::ansi::status::write_decrqss;
use uncurses::event::{Event, SettingReport};
use uncurses::program::Program;

fn main() -> std::io::Result<()> {
    let mut program = Program::stdio()?;
    let mut sgr = None;
    let result = (|| {
        program.init()?;
        write_decrqss(program.screen_mut(), "m")?;
        program.screen_mut().flush()?;
        let mut keys = Vec::new();
        let deadline = Instant::now() + Duration::from_millis(300);
        'wait: while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            if !program.poll_event(Some(remaining))? {
                break;
            }
            while let Some(event) = program.try_read_event()? {
                match event {
                    Event::SettingReport(SettingReport::Sgr(report)) => {
                        sgr = Some(report.style());
                        break 'wait;
                    }
                    Event::SettingReport(SettingReport::Unrecognized) => break 'wait,
                    Event::KeyPress(_) | Event::KeyRelease(_) => keys.push(event),
                    _ => {}
                }
            }
        }
        for event in keys.into_iter().rev() {
            program.unread_event(event);
        }
        Ok(())
    })();
    let finish = program.finish();
    result.and(finish)?;
    println!("Text attributes: {sgr:?}");
    Ok(())
}
```

`SettingReport::Sgr` holds an `ansi::sgr::Sgr` value.
Its `params` field contains semicolon-separated groups of colon-separated `u16` values.
Omitted values become zero.
The `style()` helper applies these parameters to the default `Style`.
Unknown parameters remain in `params` and leave the style unchanged.

Other settings arrive as `SettingReport::Raw`, with the complete CSI body.
A refusal arrives as `SettingReport::Unrecognized` and identifies no setting.
Send one DECRQSS at a time, or track request order to identify refusals.
Keep current settings in application state alongside the capability record.

## Read a clipboard reply

Call `program.request_system_clipboard()?` or
`program.request_primary_clipboard()?`.
The terminal decides whether its access policy permits a reply.
Use a caller deadline if your application must stop the wait.

The reply arrives through `ClipboardStart`, zero or more `ClipboardChunk`
events, and `ClipboardEnd`.
Keep the selection from the start event when your application needs it.
Process each chunk as it arrives to keep memory use independent of the total
payload size.
Chunks contain raw wire bytes, normally base64.
Chunk boundaries can split a base64 group, so retain partial groups if you
decode the payload incrementally.

This current-source fragment counts bytes without retaining clipboard contents:

```rust
use uncurses::event::Event;

fn observe_clipboard(event: Event, bytes: &mut usize) {
    match event {
        Event::ClipboardStart { .. } => *bytes = 0,
        Event::ClipboardChunk(chunk) => *bytes += chunk.len(),
        Event::ClipboardEnd { complete } => {
            println!("Clipboard: {bytes} wire bytes; complete: {complete}");
        }
        _ => {}
    }
}
```

Treat `complete: false` as an interrupted transfer.
The source ends an active reply after two seconds without new input.
It delivers retained bytes before the incomplete end event.
Use `EventSource::with_clipboard_idle_timeout` to choose another idle timeout.
Use `set_clipboard_idle_timeout` on an existing source.
Pass `None` to preserve framing through long pauses.
The setter restarts the idle wait during a reply and refreshes active async waits.

Call `EventSource::end_clipboard()` for explicit recovery.
It delivers retained bytes before an incomplete end and wakes active async readers.
Later bytes count as ordinary input.
Idle recovery is a heuristic: keys before expiry can become payload, and delayed
payload after expiry can become keys.

Caller timeouts and wakes preserve a reply, subject to its independent idle timeout.
A fatal input or readiness error can end your read loop.
Discard any unfinished transfer when your application stops that loop.
See the [`ClipboardEnd` contract](/api/uncurses/event/enum.Event.html#variant.ClipboardEnd)
for framing and input-error details.

Run `cargo run --example clipboard` for a complete example with a caller
deadline and terminal cleanup.
It reports the byte and chunk counts, rather than clipboard contents.
Add `-- --no-idle-timeout` to disable idle recovery in that example.

## Compose application probes

A local probe owns query selection and returns its own record.
It implements the `uncurses::probe::Probe` trait, and its record implements `Record`.
A combined probe writes the local probe beside core and domain probes, so one call sends the batch.
Use typed core events and ANSI helpers to implement the protocol.
The [Custom probes guide]({{< relref "custom-probes.md" >}}) contains a complete local module.
Run `cargo run --example probe_batch` for the executable counterpart.
Add `-- --replay` to use deterministic replies with an in-memory writer.

## Query through a writer

Core, Glyph, and application probes accept any `std::io::Write`.
Use an `EventSource` to decode replies when your application owns terminal setup.
The [`ansi` module](/api/uncurses/ansi/index.html) supplies named request constants and protocol writers.
Pass `Terminator::PrimaryDa` to the final probe when you want that collection boundary.
Flush the writer and use an application deadline.

The `query` example shows direct requests and typed replies.
The `gradient` example applies color evidence through `Program`.
The `async_screen` example collects replies in a `tokio::select!` loop.
