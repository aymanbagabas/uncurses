---
name: uncurses
description: Use for Rust terminal applications with uncurses or uncurses-ratatui, including code that imports uncurses::. Covers basic terminal behavior, terminal standards, and optional protocol extensions supported by uncurses. Includes sessions, drawing, input, capability queries, async events, the ownership model, examples, and API pitfalls.
version: 0.1.0
---

# uncurses

uncurses provides terminal UI components for Rust. It communicates directly
with modern terminals and discovers capabilities through queries instead of
terminfo. This skill covers the ownership model and common mistakes. Use
[the website](https://uncurses.org), rustdoc, and the source for detailed API information.

Use this skill in applications that depend on uncurses. For changes to the
uncurses repository, read its `AGENTS.md` and `CONTRIBUTING.md`.

The examples below target the repository source, which can differ from a
published release. Check the application's dependency version and Git revision
in `Cargo.lock` before copying a sample. Use the source at that revision, or the
version-matched [docs.rs reference](https://docs.rs/uncurses), to confirm APIs.
An installed copy of this skill can be separate from the uncurses checkout.

## Mental model

- `Program` owns the terminal session, input source, mode state, and a
  `Screen`. Use `Program::stdio()` for a session over standard input and output.
- `Screen<W>` joins a canvas and a renderer to a queue and a writer. Draw
  through `program.screen_mut()`, then call `render()` to write what changed.
  For output alone, use `Screen::new(writer, size)` with any `Write`.
- `uncurses::renderer::Canvas` holds `Glyph` and `Pen` arrays the
  application may own (`Canvas::try_from_storage`); split `rows_mut()` to
  paint disjoint bands on threads. `Renderer::render(&mut canvas, &mut out)`
  appends the bytes; `History::Damage` keeps no image of the terminal, and
  `set_placement` chooses fullscreen, inline, or a shared screen. A
  standalone renderer starts fullscreen. In raw mode, drop
  `Optimizations::ONLCR` from `set_optimizations` for shorter moves. The pen
  and cursor carry over between frames: call `reset_pen` before anything else
  writes to the terminal, and `forget_pen` and `invalidate_tracked_cursor`
  after.
- `program.init()` enters raw mode and applies default session settings.
  Select queries on `uncurses::probe::Probe::new(program.env())`.
  `probe.query_capabilities(program.screen_mut(), true)?` writes requests and
  returns an application-owned `Capabilities` record. Flush the screen afterward.
- `program.finish()` consumes the program and restores the terminal. Call it
  after both success and failure, including a failed initialization.
- The default session draws **inline**, with a visible cursor. Use
  `program.enter_alt_screen()?` for the alt screen and `program.hide_cursor()?`
  for a hidden cursor.
- Cell coordinates are **0-based**, with the origin at the top left. Screen
  coordinates are relative to the managed area. Mouse coordinates describe
  positions in the physical terminal.

## The canonical skeleton

Use this shape for a synchronous inline application:

```rust
use uncurses::buffer::Bounded;
use uncurses::event::Event;
use uncurses::program::Program;
use uncurses::style::Style;
use uncurses::text::TextSurface;

fn main() -> std::io::Result<()> {
    let mut program = Program::stdio()?;
    let result = (|| {
        program.init()?;
        let width = program.screen().width();
        program.screen_mut().resize((width, 2));

        loop {
            let screen = program.screen_mut();
            screen.set_str((0, 0), "Hello! Press q to quit.", Style::new());
            screen.render()?;

            match program.read_event()? {
                Event::KeyPress(key) if key.matches_any(["q", "ctrl+c"]) => break,
                Event::Resize(_) => program.autoresize()?,
                _ => {}
            }
        }
        Ok(())
    })();

    let finish = program.finish();
    result.and(finish)
}
```

The closure keeps teardown reachable when initialization, rendering,
or input fails. Both operations run before `result.and(finish)` selects the
error to return.

For inline apps, reserve a trailing blank row for the shell prompt. The
example uses two rows for one text line.

This minimal example uses the default session settings. Add explicit
capability discovery when the application needs terminal reports or automatic
mode adoption, as described below.

## Events and capability discovery

Reads return events without changes and never change program state.
`program.read_event()`, `try_read_event()`, `program.event_stream()`, and
reads through `program.event_source()` yield the same events. Replies to
terminal queries are ordinary events. The application matches each reply to
its request and keeps the values it needs, such as sizes and the origin.
Use one input consumer in steady state; shared readers compete for events.

Cursor and Primary DA replies carry no request ID. Keep at most one such
request in flight, or match replies in request order yourself. A standard
cursor report on row 1, column 1 to 16, also spells modified F3: the decoder
emits an F3 `KeyPress`, then the `CursorPosition`. The code that owns the open
request suppresses that F3. A real modified F3 can also match during this interval.

- `read_event(&mut self)` blocks until an event arrives.
- `try_read_event(&mut self)` returns `io::Result<Option<Event>>`.
  `Ok(None)` means the queue is empty. Reads never write to the terminal.
- `poll_event(&self, timeout)` drives input and reports availability. Follow
  `Ok(true)` with a read to remove the event.
- `Probe::new(env)` captures relevant environment values by value.
  It selects session modes, keyboard protocols,
  and terminal identity.
  It selects `RGB`/`Tc` queries when the environment does not establish truecolor.
  Program color overrides do not affect that selection.
  `termcap: None` selects automatic discovery; `Some(names)` selects exact names.
  `Some(vec![])` skips termcap queries.
  Clear mode lists or set flags to `false` to omit other queries.
  Select cursor measurements and color-value queries explicitly.
  Each termcap name produces one XTGETTCAP request.
- Configure probes before you borrow the screen.
  Write several probes through the same screen writer.
  Set `terminator = true` on the final probe to append DA1.
  Flush once, then end the screen borrow before collection.
- `caps.record(&ev)` updates identified replies and returns `()`.
  Broadcast DA1 to all records before the application ends startup.
  Use a deadline and preserve keys in an application queue or replay them afterward.
  A timeout leaves requests active. Identified late replies remain recordable.
  Multiplexers can deliver replies after DA1.
- For `eaw_width`, check that the terminal has at least three columns.
  Use a blank row: the query writes an ellipsis and erases two cells.
  It leaves the cursor at column zero.
  Invalidate erased content and the tracked cursor after direct cursor changes.
  Route multiple CPR replies with an application counter based on selected query order.
  Missing, late, or stray CPR has no request identity.
- `program.apply_defaults(&caps)?` acts on a core record: it adopts
  preferred modes, sets Backspace decoding, applies the ambiguous width,
  upgrades to true color, and draws with the shorter sequences the terminal
  is known to take. Explicit mode, Backspace, and `set_optimizations` choices
  win over the record.
- `ProgramOptions` holds initialization settings and adoption preferences.
  Pass custom options to `Program::with_options(terminal, options)`.
  `new(terminal)`, `stdio()`, and `open()` store default options.
  `with_event_source(terminal, source, options)` accepts explicit options.
  `init()` applies the stored startup settings.
  Its adoption fields are `prefer_grapheme_clusters`, `prefer_in_band_resize`,
  `prefer_synchronized_output`, and `prefer_probed_optimizations`.
  The preferences default to true; `ProgramOptions::new()` sets them to false.
  They guide `apply_defaults` after confirmed support, rather than initialization.
  `Probe` holds query choices. Caller configuration stays unchanged.
- Optional capability values stay unknown until a reply supplies evidence.
  Boolean helpers report confirmed support.
  Domain records belong to domain libraries; managers consume their own records.
  Keep changing runtime values in separate application state.
  See the [custom probe guide](https://uncurses.org/docs/guides/custom-probes/)
  and `examples/examples/probe_batch.rs` for composition.
- Call `program.autoresize()?` on `Event::Resize` to refit the managed area.
  `program.get_window_size()?` asks the operating system for the full size.
  Inline, it preserves the managed height; on the alt screen, it uses the full
  terminal size.

## Drawing and cursor pitfalls

- Import `TextSurface` for `set_str` and text measurement. Import `Bounded`
  for dimensions and `SurfaceMut` for cell writes and `clear`.
- `set_str` paints literal text with the supplied style. Use `text::Painter`
  when the input contains ANSI styling or hyperlink escapes.
- `Style` is a copyable visual value. Cells store hyperlinks separately.
  `Cell::set_link(Some(Arc::new(Link { url, params })))` attaches a link.
  Import `std::sync::Arc` and `uncurses::style::Link`.
  `Cell::link()` borrows the handle. `set_style` preserves the link.
  `set_link(None)` clears it. An SGR reset preserves an active OSC 8 link.
- `set_str_truncate(pos, s, s_style, tail, tail_style)` uses separate text
  and indicator styles. `set_str_rect_truncate` takes a rectangle instead of
  a position. Both `TextSurface` and `Painter` use this argument order.
- Measure text with the destination's width policy, such as `screen.str_width`.
  Byte length and character count can differ from terminal column width.
- `Cell::new(content, width)` starts with the default style and no link.
  Use `.with_style(style)` and `.with_link(shared_link)` in either order.
  The builders preserve the other presentation fields.
  Use `cell.style()` to read a style and `cell.set_style(style)` to change it.
  Use `cell.content()` and
  `cell.width()` to read the content and width. Surface writes
  create continuation cells automatically. Prefer `set_str` for ordinary text.
- `screen.set_cursor_position((x, y))` stages a position that persists across
  frames. `render()` applies it after the cell diff.
  `clear_cursor_position()` ends this placement policy and preserves visibility.
- Use `program.show_cursor()` / `hide_cursor()` for terminal visibility.
  `screen.move_cursor_to()` / `move_cursor_by()` move and flush immediately.
- Program mode methods keep related screen properties consistent with the terminal.
  Screen property setters configure the renderer; use the program methods
  for session changes such as the alt screen or grapheme mode.

## Keyboard and mouse pitfalls

- Match the space bar with `KeyCode::Space`. Enter, Tab, and Backspace also
  use named variants. Legacy decoder flags control ambiguous input.
- Prefer `key.matches("ctrl+c")` or `key.matches_any(["esc", "ctrl+c"])`.
  General bindings check typed text, then key identity at any location.
  Explicit locations, such as `"kpenter"` or `"rightctrl"`, require exact identity.
  Equality and hashing use the code, location, and modifiers, with lock bits excluded.
- Read the public `key.location` field for `Standard`, `Left`, `Right`, or `Keypad`.
  Keypad Enter uses `KeyCode::Enter`; both Ctrl keys use `KeyCode::Ctrl`.
  `Standard` also covers input that leaves the location unspecified.
- For text entry, read `key.text`. Display formats a key binding, such as
  `"space"`. `key.char()` reads the code's character, including a space for
  `KeyCode::Space`; use `text` for the produced glyph.
- `ProgramOptions::legacy_keys` sets initial decoder flags. Use
  `program.decoder_flags()` and `set_decoder_flags(flags)` for runtime changes.
  Those changes preserve options, terminal modes, and already-decoded events.
  Legacy LF defaults to Ctrl+J; `DecoderFlags::LF_IS_ENTER` selects Enter.
- Backarrow reports update decoding. `program.set_backspace_mode(bool)` also
  changes the terminal mode and records a choice for teardown and resume.
- `program.enable_mouse(MouseTracking::empty())?` enables basic button and
  drag reports. `MOTION` adds hover; `PIXELS` requests pixel coordinates.
  Requests are unconditional; unsupported terminals ignore them.
  Use `program.disable_mouse()?` to disable tracking.
- For inline mouse input, call `program.request_origin()?`.
  Count these requests. Pass the position
  of each matching `Event::CursorPosition` reply to
  `program.set_origin(position)`. Then `mouse_to_origin` gives local
  coordinates. Refresh the origin after resize or resume. Check physical bounds
  first: `mouse_to_origin` clamps positions above or left of the origin to zero.
- Convert pixel reports to cells before the origin offset. Keep the
  `Event::WindowPixelSize` reply to `request_window_pixel_size()`, and call
  `uncurses::event::mouse_pixel_to_cell` with it and the grid size. Request
  the size again after a resize or a font change.
- Use `::empty()` for empty `KeyModifiers`, `AttrFlags`, `MouseTracking`, and
  kitty keyboard flags.

## Async events

With the `async` feature, `program.event_stream()` returns an owned
`EventStream` over the shared decoder. It implements
`futures_core::Stream<Item = io::Result<Event>>` and works with
futures-compatible executors. Handle each item error, then handle the event
as in a sync loop. Pass the same event to a capability record when a batch is
open.

See `examples/examples/async_screen.rs` for an event loop with a frame timer.

## ratatui

`uncurses-ratatui::UncursesBackend` owns a terminal and a shared `EventSource`.
Ratatui selects changed cells, and the backend encodes them with uncurses ANSI helpers.
`init()` enters raw mode only. Call `enable_bracketed_paste()`, `enable_mouse()`, and other mode methods after it.
Use `BackendOptions` for legacy key mappings.
Access the device through `terminal()` and the decoder through `event_source()`.
Sync backend reads and the async backend stream yield the same events.
Use `request_background_color()`, `request_mode()`, and other request methods
to query only the values the app needs. Each method flushes its request.
Handle replies in the event loop and use a deadline if the app needs to wait.
Backend methods such as `set_title`, `set_kitty_keyboard`, and `enable_focus_events`
record each mode. `pause`, `resume`, Unix `suspend`, and `restore` replay or reset them.
Call `terminal.clear()` after `resume` to repaint the full frame.
Ratatui asks for the cursor position during inline setup and on a
resized draw. The backend sends the request, waits up to 100 ms for the first
cursor report, drops the F3 key that a row-1 report also spells, and puts the
other events back for your loop. A timeout leaves cursor replies pending.
Read replies to your own cursor requests before the next `draw`.

See `examples/examples/ratatui_hello_world.rs` for setup, drawing, and teardown.

## Cargo features

- `async`: runtime-independent `EventStream` support.

Width and grapheme segmentation always use ICU4X data.

## Protocol-specific tasks

For raw Kitty drag and drop, start with the
[drag and drop API](https://uncurses.org/api/uncurses/ansi/drag_drop/) and
`examples/examples/drag_drop.rs`. Applications handle registration, MIME
selection, payload encoding, and transfer completion through the raw interface.
See the [Kitty protocol](https://sw.kovidgoyal.net/kitty/dnd-protocol/) for
terminal requirements.

To draw custom vector icons without a patched font, use the
[Glyph Protocol API](https://uncurses.org/api/uncurses/ansi/glyph/) and
`examples/examples/glyph.rs`. Select `uncurses_glyph::Probe::support`.
Its constructor captures the environment by value and applies Apple Terminal APC safety rules.
Batch it beside the core probe and record identified Glyph events in `uncurses_glyph::Capabilities`.
Send registrations after `caps.support()` confirms support. Print a
registered codepoint as ordinary text, and keep a fallback character for
terminals without support. See the [protocol specification](https://github.com/raphamorim/rio/blob/main/specs/glyph-protocol.md).

For task state, progress, and child records, use the
[program-status guide](https://uncurses.org/docs/guides/program-status/) and
`examples/examples/program_status.rs`. Supporting terminals choose how to
display reports. Check the guide before assuming that a terminal supports them.

To let a terminal bring the program back after it restarts, use the
[program-resume guide](https://uncurses.org/docs/guides/program-resume/) and
`examples/examples/program_resume.rs`. Put the state the program needs in the
resume command, clear the record only when the user ends the program, and remove
`OSC7577_TOKEN` from the environment of child processes.

## Where to look next

Example paths in this skill refer to the
[uncurses repository](https://github.com/aymanbagabas/uncurses/tree/main/examples/examples),
not the application or the installed skill directory. Select the matching
revision before reading an example. From an uncurses checkout, run
`cargo run -p examples --example <name>`.

- **Minimal / interactive:** `hello_world.rs`, `counter.rs`, `interactive.rs`, `tour.rs`
- **Inline & modal:** `inline_input.rs`, `modal_inline.rs`, `marquee_hello.rs`
- **Input:** `keylog.rs`, `legacy_keys.rs`, `input_only.rs`, `paste.rs`, `mouse.rs`,
  `cursor_pad.rs`
- **Async / custom events:** `async_screen.rs`, `async_arcade.rs`, `async_input.rs`,
  `custom_events.rs`
- **Capabilities / colors:** `query.rs`, `query_colors.rs`
- **Output / low level:** `draw_only.rs`, `low_level.rs`, `terminal.rs`, `offscreen.rs`
- **ratatui:** `ratatui_hello_world.rs`, `ratatui_user_input.rs`, `ratatui_popup.rs`, `ratatui_modes.rs`
- **Styling:** `styles.rs`, `gradient.rs`
- **Raw drag and drop:** `drag_drop.rs`
- **Glyph Protocol:** `glyph.rs`
- **Program status:** `program_status.rs`
- **Program resume:** `program_resume.rs`

Use public `program`, `probe`, `screen`, and `event` APIs. The `renderer`,
`event::decode`, and `event::poll` modules are internal. Check the source or
rustdoc before you choose a method name.
