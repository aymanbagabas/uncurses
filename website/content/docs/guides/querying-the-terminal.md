---
title: "Querying the terminal"
weight: 6
---

Terminals can answer questions about themselves: the background color, the pixel
size of a cell, the current cursor position, and what features they support.
uncurses models this as a request you send and a reply that comes back as an
ordinary event.

## The request and reply model

You write a request, the terminal writes an answer, and that answer arrives in
the same event stream as keystrokes. There is no separate "query" channel.

```mermaid
flowchart TB
  accTitle: A terminal query and reply
  accDescr {
    The application requests the background color from the terminal.
    The terminal replies.
    The application receives a BackgroundColor event in its event loop.
  }
  req["program.request_background_color()"]
  req --> term["terminal"]
  term --> ev["Event::BackgroundColor(color) in your event loop"]
```

{{< callout type="info" >}}
`Program::init()` and `Program::init_with()` set the session up and ask nothing
about what the terminal can do. They do write: raw mode, tab stops, and the
options you turned on. The capability queries below are always a call you make.
{{< /callout >}}

## Capability probing

Create a `Probe` and call
`probe.query_capabilities(&mut program, &extra_bytes)?` to ask for the standard
capability set. The probe's fields select the optional queries and the modes to
adopt later. `query_capabilities` writes the default queries, then your extra
bytes, then Primary Device Attributes last, and flushes. It returns a
`Capabilities` record for that batch.

`Probe::modes` selects ANSI and DEC mode queries. Its default contains
synchronized output, Unicode core, and in-band resize. Add
`Mode::BACKARROW_KEY` to query Backarrow mode. Add any other `Mode` to query
its state. The record keeps each reply, and the program changes only the modes
it adopts. To change a mode, call `program.set_mode(mode)` or
`program.reset_mode(mode)`. Requests follow the list order.
The separate Kitty keyboard query is enabled by default. Set
`Probe::kitty_keyboard` to `false` to skip it. Query selection does not change
mode adoption. `caps.queried_modes()` lists the mode queries the probe sent.
The record also accepts replies to queries outside the batch.
Use `Probe::new()` to start with optional queries and adoption flags disabled.

The default width probe writes an ellipsis at column zero, then erases the first
two cells on the current row. Run it on a blank row before drawing. It leaves
the cursor at column zero. Set `eaw_width` to `false` to skip this probe and
preserve the row.

The replies arrive as ordinary events in your own loop. Pass each event to
`caps.record(&event)`. The record keeps the replies that describe the terminal,
and the event stays yours, so the loop still handles keys that arrive during the
wait. `record` returns `true` at the batch's own Primary DA reply. That reply is
the sentinel: its request was sent last, so every earlier reply in the batch has
already arrived.

Bound the wait with `poll_event(Some(timeout))`. A silent terminal never
answers, including the sentinel.

Cursor position and Primary DA replies carry no request ID, so the record
matches them by request order. Read every reply to an earlier cursor or
Primary DA request before you call `query_capabilities`. Send no such request
until the batch completes. A timeout does not cancel a request: the terminal
can still answer later.

Set `Probe::program_status` to `true` to include OSC 7501 support detection.
See the [program status guide]({{< relref "program-status.md" >}}).
Set `Probe::drag_drop` to `true` to query Kitty drag and drop support, then
read `caps.drag_drop()`. See the [drag and drop API](/api/uncurses/ansi/drag_drop/).
Set `Probe::glyph_protocol` to `true` to query Glyph Protocol support, then
read the accepted formats from `caps.glyph_protocol()`. See the
[Glyph Protocol API](/api/uncurses/ansi/glyph/).
These fields default to `false`.

Apple Terminal mishandles APC strings, so the probe skips the Glyph Protocol
query there. Keep APC queries out of the `extra` bytes on Apple Terminal too.

`caps.sixel()` and `caps.clipboard_write()` report Primary DA attributes.
The clipboard attribute reports writes to the system clipboard or an empty
selector; clipboard reads require a separate request. A `false` result means
the record does not confirm support, not that the terminal lacks the feature.

```rust
use std::time::{Duration, Instant};

use uncurses::ansi::mode::Mode;
use uncurses::program::{Probe, Program};

fn main() -> std::io::Result<()> {
    let mut program = Program::stdio()?;
    let result = (|| {
        program.init()?;
        let probe = Probe {
            eaw_width: false,
            modes: vec![Mode::SYNCHRONIZED_OUTPUT, Mode::BACKARROW_KEY],
            kitty_keyboard: false,
            ..Probe::default()
        };
        let mut caps = probe.query_capabilities(&mut program, &[])?;

        let deadline = Instant::now() + Duration::from_millis(300);
        'wait: while let Some(timeout) = deadline.checked_duration_since(Instant::now()) {
            if !program.poll_event(Some(timeout))? {
                break;
            }
            while let Some(event) = program.try_read_event()? {
                if caps.record(&event) {
                    break 'wait;
                }
            }
        }

        program.apply_capabilities(&probe, &caps)?;
        let _name = caps.terminal_name();
        let _sixel = caps.sixel();
        let _clipboard_write = caps.clipboard_write();
        Ok(())
    })();

    let finish = program.finish();
    result.and(finish)
}
```

## Applying what the terminal reported

Call `program.apply_capabilities(&probe, &caps)?` when `record` returns `true`,
or at any later time. Pass the probe that sent the batch. It acts on the record
as follows:

- It adopts synchronized output, grapheme clusters, and in-band resize when the
  terminal reports them. Each one is gated by a `Probe` field that
  defaults to `true`: `synchronized_output`,
  `grapheme_clusters`, and `in_band_resize`.
- It sets how the decoder reads Backspace from a Backarrow mode report, until
  `set_backspace_mode` selects a mode.
- It applies the measured East Asian Ambiguous width to the screen.
- It upgrades the color profile to true color after an `RGB` or `Tc` termcap
  reply, and for Apple's Terminal.app from version 470.

What adoption does differs by capability. Grapheme-cluster mode and in-band
resize are terminal modes, so adopting one emits the mode, records it in the
program's emitted-mode set, and `finish()` undoes it. Synchronized output is a
render property: adoption only tells the screen to start wrapping frames in the
2026 markers, so nothing is written at adoption time and there is nothing for
`finish()` to undo. An explicit `enable_*` or `disable_*` call settles a mode,
and adoption leaves a settled mode as it is. The ambiguous width and the color
profile follow the record on each call, so set your own values after it.

Text measured before the call keeps its old widths. Rewrite text after a change
to grapheme clusters or the ambiguous width.

## Keeping the record

The record accepts every reply that describes the terminal, not only the ones
`query_capabilities` asks for. Keep passing events to it, and a
`request_background_color` answered mid-session updates it too. Keep the record
wherever your application keeps its other state.

Sizes are not part of the record, because every resize changes them.
`program.get_window_size()?` asks the operating system for the current size in
cells (and in pixels, where the platform reports them). When you need a pixel
size from the terminal, keep the `WindowPixelSize` or `CellPixelSize` event in
your own state, as shown in [Mouse input]({{< relref "mouse-input.md" >}}).

Each size reply carries a [`Size`](/api/uncurses/layout/struct.Size.html) value.
`WindowCellSize(size)` reports `size.width` columns by `size.height` rows.
`WindowPixelSize(size)` reports the text-area pixel dimensions, width by height.
Window decorations and the scrollbar are outside the text area.
`CellPixelSize(size)` reports one cell's pixel width and height.
`Resize(Winsize)` reports a size change with both cell and pixel dimensions.
Its pixel dimensions are zero when unknown.
Run `cargo run --example query` to see the three size replies that your terminal supports.

## Asking one question

`Program` also has `request_*` methods for common queries. Each one sends the
request and flushes; the reply shows up later as an `Event` you match on in your
loop.

```rust
use std::time::{Duration, Instant};

use uncurses::event::Event;
use uncurses::program::Program;

fn main() -> std::io::Result<()> {
    let mut program = Program::stdio()?;
    program.init()?;
    program.request_background_color()?;

    let deadline = Instant::now() + Duration::from_millis(300);
    'wait: while let Some(timeout) = deadline.checked_duration_since(Instant::now()) {
        if !program.poll_event(Some(timeout))? {
            break;
        }
        while let Some(ev) = program.try_read_event()? {
            if let Event::BackgroundColor(color) = ev {
                let _ = color;
                break 'wait;
            }
        }
    }

    program.finish()
}
```

These cover the everyday questions: the foreground, background, cursor, and
palette colors; the cell and window pixel size; the cursor position; the color
scheme (dark or light); terminal visibility; mode state; clipboard contents; and
feature probes like kitty keyboard and modify-other-keys. For the complete set,
scan the `request_*` methods on
[`Program`](/api/uncurses/program/struct.Program.html) in the API
reference; each one documents the exact `Event` variant used for its reply.

For cursor reports distinct from modified F3, use
`program.request_extended_cursor_position()?` on terminals that support DECXCPR.
The reply arrives as `Event::CursorPosition { position, page }`.
`position` holds zero-based cell coordinates.
`page` holds the reported one-based page number, or zero when absent.
`request_cursor_position()` requests standard CPR.
Run `cargo run --example query -- --extended` to try the extended request.

A standard report on row 1, column 1 to 16, has the same bytes as legacy
modified F3. For that report, you get a `KeyPress` for F3 first, and then the
`CursorPosition` event. While a standard request is open, drop F3 key presses
in your loop. A real modified F3 can have the same bytes, so this can drop that
key while the request waits. Store the position for your cursor query. Call
`set_origin` only when the reply matches a `request_origin` call:

```rust
let cursor_position = match event {
    Event::KeyPress(key) if waiting_for_cursor && key.code == KeyCode::F(3) => None,
    Event::CursorPosition { position, .. } if waiting_for_cursor => {
        waiting_for_cursor = false;
        Some(position)
    }
    _ => None,
};
```

`examples/examples/calculator.rs` uses this pattern for its origin requests.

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

## Extra queries in the capability batch

If you want your own query to share the Primary DA sentinel, pass its bytes as
`extra`. uncurses writes them after the default capability queries and before the
sentinel, so the same drain loop covers both the built-in replies and yours.

Replace the empty `MY_EXTRA_QUERY` placeholder with your query bytes.
Handle its reply in the loop alongside `caps.record(&event)`.

```rust
use std::time::{Duration, Instant};

use uncurses::program::{Probe, Program};

const MY_EXTRA_QUERY: &[u8] = b"";

fn main() -> std::io::Result<()> {
    let mut program = Program::stdio()?;
    let result = (|| {
        program.init()?;
        let probe = Probe {
            eaw_width: false,
            ..Probe::default()
        };
        let mut caps = probe.query_capabilities(&mut program, MY_EXTRA_QUERY)?;

        let deadline = Instant::now() + Duration::from_millis(300);
        'wait: while let Some(timeout) = deadline.checked_duration_since(Instant::now()) {
            if !program.poll_event(Some(timeout))? {
                break;
            }
            while let Some(event) = program.try_read_event()? {
                // Handle your extra query's reply here.
                if caps.record(&event) {
                    break 'wait;
                }
            }
        }

        program.apply_capabilities(&probe, &caps)?;
        Ok(())
    })();

    let finish = program.finish();
    result.and(finish)
}
```

## Asking for a current setting

The queries above ask what a terminal can do. DECRQSS asks what it is doing
right now: the active text attributes, the current cursor style. That makes it a
different kind of question, so it sits outside the default capability set and you
send it as an extra query.

```rust
use std::time::{Duration, Instant};

use uncurses::ansi::status::write_decrqss;
use uncurses::event::{Event, SettingReport};
use uncurses::program::{Probe, Program};

fn main() -> std::io::Result<()> {
    let mut program = Program::stdio()?;
    let result = (|| {
        program.init()?;

        let mut query = Vec::new();
        write_decrqss(&mut query, "m")?; // "m" is SGR, the active text attributes
        let probe = Probe {
            eaw_width: false,
            ..Probe::default()
        };
        let mut caps = probe.query_capabilities(&mut program, &query)?;

        let mut sgr = None;
        let deadline = Instant::now() + Duration::from_millis(300);
        'wait: while let Some(timeout) = deadline.checked_duration_since(Instant::now()) {
            if !program.poll_event(Some(timeout))? {
                break;
            }
            while let Some(event) = program.try_read_event()? {
                if caps.record(&event) {
                    break 'wait;
                }
                match event {
                    Event::SettingReport(SettingReport::Sgr(report)) => {
                        sgr = Some(report.style())
                    }
                    Event::SettingReport(SettingReport::Unrecognized) => sgr = None,
                    _ => {}
                }
            }
        }

        program.apply_capabilities(&probe, &caps)?;
        let _ = sgr;
        Ok(())
    })();

    let finish = program.finish();
    result.and(finish)
}
```

`SettingReport::Sgr` holds an `ansi::sgr::Sgr` value. Its `params` field contains
semicolon-separated groups of colon-separated `u16` values. Omitted values
become zero. The `style()` helper applies these parameters to the default
`Style`. Unknown parameters remain in `params` and do not change the style.
The `sgr_report` example shows the conversion without a terminal:
`cargo run --example sgr_report`.

The other typed setting reply is `SettingReport::CursorStyle`.
Other settings arrive as `SettingReport::Raw`, with the complete CSI body.
A refusal arrives as `SettingReport::Unrecognized` and identifies no setting.
Send one DECRQSS at a time, or track request order to identify refusals.
Keep current settings in your application state alongside the capability record.

## Asking without a Program

Without `Program`, a request is just bytes you write to the terminal, and the
reply comes back through an `EventSource`. The
[`ansi`](/api/uncurses/ansi/index.html) module has named constants for common
requests, but any escape you write works the same way. Send Primary DA last if
you want a terminator, and use a deadline for terminals that do not answer.

The `query` example (`cargo run --example query`) shows this raw-byte pattern.
The `gradient` example shows the usual app pattern: call
`probe.query_capabilities(&mut program, &[])?`, pass each event in the normal
loop to the record, and apply the record when the batch completes. The
`async_screen` example shows the same pattern in a `tokio::select!` loop.
