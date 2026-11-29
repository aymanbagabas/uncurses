//! [`Program`] — the interactive terminal session.
//!
//! `Program<I, O>` is what you build a terminal application on. It owns the
//! things a session needs and a [`Screen`] to render with:
//!
//! - a [`Terminal`] for the raw-mode lifecycle,
//! - an [`EventSource`] for decoded input,
//! - the terminal and input modes (mouse, bracketed paste, focus reporting,
//!   in-band resize, titles, colors, cursor style, keyboard enhancements),
//!   tracked so they can be torn down on a shell handoff and re-applied after,
//! - the [`Capabilities`] the terminal has reported, recorded from replies as
//!   they pass through the read path.
//!
//! Drawing is not on `Program`. Reach the renderer with
//! [`screen_mut`](Program::screen_mut) and call
//! [`render`](Screen::render) on it — that is the only `render` in the crate,
//! and the only `flush`.
//!
//! Construction is inert: [`Program::new`] (and the [`stdio`](Program::stdio)
//! / [`open`](Program::open) shortcuts) only build the program. Begin a
//! session with [`Program::init`], which enters raw mode. Nothing is probed
//! unless you ask: call [`Program::query_capabilities`] for that. Teardown is
//! explicit: there is **no** `Drop`.
//! Hand the terminal back to the shell with [`Program::finish`] (consume),
//! [`Program::pause`] (keep, e.g. to shell out), or Unix `Program::suspend`
//! (pause, then stop the process with `SIGTSTP`); resume a
//! paused/suspended program with [`Program::resume`].
//!
//! ```no_run
//! use uncurses::program::Program;
//! use uncurses::style::Style;
//! use uncurses::text::TextSurface;
//!
//! # fn main() -> std::io::Result<()> {
//! let mut program = Program::open()?; // build over /dev/tty
//! program.init()?; // raw mode; probes nothing on its own
//! program.enter_alt_screen()?;
//!
//! let screen = program.screen_mut();
//! screen.set_str((0, 0), "hello", Style::default());
//! screen.render()?;
//!
//! let event = program.read_event()?; // reply tracking is automatic
//! program.finish()?; // restore the terminal
//! # Ok(())
//! # }
//! ```
//!
//! # Options and defaults
//!
//! [`init`](Program::init) uses [`ProgramOptions::default`];
//! [`init_with`](Program::init_with) takes an explicit [`ProgramOptions`] to
//! choose whether to enable bracketed paste and mouse tracking at startup.
//! Those take effect immediately at init.
//!
//! The `prefer_*` fields are discovery-driven instead: they enable
//! grapheme-cluster mode, in-band resize, synchronized output, and keyboard
//! enhancements once the terminal reports support. Since a program never probes
//! on its own, that means calling
//! [`query_capabilities`](Program::query_capabilities) and
//! reading the replies (see [`capabilities`](Program::capabilities)).
//!
//! [`Terminal`]: crate::terminal::Terminal
//! [`EventSource`]: crate::event::EventSource

mod modes;
mod state;
#[cfg(test)]
mod tests;

pub use crate::ansi::program_status::{ProgramStatus, ProgramStatusKind, ProgramStatusState};
use state::PendingQuery;
pub use state::{Capabilities, State};

use std::collections::VecDeque;
use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bitflags::bitflags;

use crate::ansi::{kitty::KittyKeyboardFlags, mode, progress};
use crate::color::Profile;
use crate::event::Input;
use crate::event::decode::{ConsumedReply, ExpectedReplies, ExpectedReply};
use crate::event::{DecoderFlags, Event, EventSource};
use crate::layout::{Position, Size};
use crate::renderer::Optimizations;
use crate::screen::Screen;
use crate::terminal::{AsTerminalHandle, Terminal};

/// An interactive terminal session composing a [`Terminal`], an
/// [`EventSource`], and a [`Screen`] to render with. See
/// the [module documentation](self) for the lifecycle.
///
/// `Program` is [`Send`] and [`Sync`] whenever its input and output handles
/// are, so it can be moved onto another thread or held across an `.await`
/// point in a multi-threaded async runtime.
///
/// [`Terminal`]: crate::terminal::Terminal
/// [`EventSource`]: crate::event::EventSource
pub struct Program<I, O>
where
    I: Input,
    O: Write,
{
    /// Owns the raw-mode state and answers the fd-bound queries (window size,
    /// is-a-tty). Never written through: output goes through `screen`, which
    /// holds a copy of the same handle, so one staging buffer keeps
    /// everything in order.
    terminal: Terminal<I, O>,
    /// The renderer. Reach it with [`screen`](Self::screen) /
    /// [`screen_mut`](Self::screen_mut).
    screen: Screen<O>,
    /// Input source behind the read path ([`Self::read_event`] and friends).
    /// Held in an `Arc<Mutex<_>>`; the lock is uncontended in the common
    /// single-reader case.
    source: Arc<Mutex<EventSource<I>>>,
    /// Interrupts a shared reader without acquiring its source lock.
    #[cfg(windows)]
    source_waker: crate::event::Waker,
    /// Events handed back by [`Self::unread_event`], which the read path
    /// drains before the source. Kept here rather than in `source` because
    /// these were already observed: routing them back through the source
    /// would observe them a second time, and a reply counts once.
    unread: VecDeque<Event>,
    state: state::State,
    /// Keep discovery bookkeeping separate from selected state. Repeated
    /// reports must preserve a later frame-level choice.
    synchronized_output_discovered: bool,
    /// Terminal capabilities, recorded by intercepting replies as they pass
    /// through the read path. Empty until [`Self::query_capabilities`] is
    /// called and the replies are read.
    caps: Capabilities,
    /// Desired default behaviors, set by [`Self::init_with`].
    options: ProgramOptions,
    /// Last observed full terminal size in cells, from resize and
    /// `WindowCellSize` reports. `None` until first observed.
    window_cells: Option<Size>,
    /// Last observed full terminal size in pixels, from resize (when it
    /// carries pixel dimensions) and `WindowPixelSize` reports. `None`
    /// until first observed.
    window_pixels: Option<Size>,
    /// Cell size in pixels as reported by the last `CSI 16 t` reply, kept
    /// until another reply replaces it. `None` until the terminal answers
    /// one; [`cell_pixels`](Self::cell_pixels) falls back to dividing the
    /// window sizes.
    cell_pixels: Option<Size>,
    /// Physical screen coordinate (0-based, from the terminal's top-left) of
    /// the managed area's top-left cell, tracked for inline sessions. Only
    /// meaningful inline; fullscreen [`origin`](Self::origin) is always
    /// `(0, 0)`. Refreshed by [`request_origin`](Self::request_origin), whose
    /// reply is captured in [`observe_event`](Self::observe_event).
    origin: Position,
    /// Ordered cursor requests and Primary DA batch boundaries. Cursor
    /// reports carry no request ID, so origin and width probes share a queue.
    pending_queries: VecDeque<PendingQuery>,
    /// Decoder-side request order, advanced as bytes arrive rather than when
    /// the application observes events. This also covers shared async readers.
    expected_replies: ExpectedReplies,
    /// Identifies this program's requests in a source shared by a hand-off.
    reply_owner: u64,
}

impl<I: Input, O: Write> Drop for Program<I, O> {
    fn drop(&mut self) {
        let mut replies = self
            .expected_replies
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        replies.active_owners.remove(&self.reply_owner);
        replies
            .consumed_replies
            .retain(|(owner, _)| *owner != self.reply_owner);
    }
}

/// Options for session setup, capability queries, and mode preferences.
///
/// [`Program::init_with`] applies `bracketed_paste`, `mouse`, `color_profile`,
/// and `legacy_keys`.
/// It stores the other options for later use.
///
/// The `query_*` fields select optional requests for
/// [`Program::query_capabilities`]. Call that method to send the queries.
///
/// The `prefer_*` fields control mode adoption when [`Program::observe_event`]
/// receives a report that confirms support for the corresponding mode.
#[derive(Debug, Clone)]
pub struct ProgramOptions {
    /// Enable bracketed paste at init. Defaults to `true`.
    pub bracketed_paste: bool,
    /// Enable mouse tracking at init with the given [`MouseTracking`] extras
    /// (see [`Program::enable_mouse`]). The request is emitted unconditionally;
    /// terminals ignore modes they do not support and degrade gracefully.
    /// Defaults to `None` (mouse tracking off).
    pub mouse: Option<MouseTracking>,
    /// Select the initial renderer color profile.
    ///
    /// `None` detects the profile from the environment and output terminal.
    /// `Some(profile)` uses the supplied profile, including for redirected output.
    /// Later capability discovery can still upgrade the profile to truecolor.
    pub color_profile: Option<Profile>,
    /// Enable grapheme-cluster mode (DEC mode 2027) once the terminal reports
    /// it as available, so the terminal and the [`Screen`] measure text the
    /// same way. Defaults to `true`.
    ///
    /// Nothing is emitted until that report arrives, which requires
    /// [`query_capabilities`](Program::query_capabilities) and a read loop.
    /// Set to `false` to keep per-code-point measurement, or call
    /// [`enable_grapheme_clusters`](Program::enable_grapheme_clusters)
    /// yourself to opt in without waiting for a report.
    pub prefer_grapheme_clusters: bool,
    /// Enable in-band resize notifications (DEC mode 2048) once the terminal
    /// reports them as available, so resizes arrive on the event stream with
    /// pixel dimensions instead of through `SIGWINCH`. Defaults to `true`.
    ///
    /// Nothing is emitted until that report arrives, which requires
    /// [`query_capabilities`](Program::query_capabilities) and a read loop.
    /// Set to `false` to stay on the signal path, or call
    /// [`enable_in_band_resize`](Program::enable_in_band_resize) yourself to
    /// opt in without waiting for a report.
    pub prefer_in_band_resize: bool,
    /// Wrap each frame in synchronized-output markers (DEC mode 2026) once the
    /// terminal reports them as available, so a frame is presented in one
    /// piece instead of tearing. Defaults to `true`.
    ///
    /// Unlike the two above this emits nothing of its own: synchronized output
    /// is a render property, so adopting it only tells the [`Screen`] to start
    /// bracketing frames. Set to `false` to keep frames unwrapped for the whole
    /// session. [`Screen::set_synchronized_output`] drives the same property
    /// directly, but the program cannot see a choice made there, so a call made
    /// before the terminal's first report is still overridden by adoption; use
    /// this field when the decision has to hold from the start.
    ///
    /// [`Screen::set_synchronized_output`]: crate::screen::Screen::set_synchronized_output
    pub prefer_synchronized_output: bool,
    /// Apply these Kitty keyboard flags once the terminal reports support.
    ///
    /// Defaults to `Some(DISAMBIGUATE_ESCAPE_CODES)`. `None` leaves keyboard
    /// enhancements unchanged. An empty flag set explicitly disables them.
    /// Call [`Program::query_capabilities`] or
    /// [`Program::request_kitty_keyboard`] and read the reply to adopt them.
    /// An explicit [`Program::set_kitty_keyboard`] call takes precedence.
    pub prefer_kitty_keyboard: Option<KittyKeyboardFlags>,
    /// Measure East Asian Ambiguous width in [`Program::query_capabilities`].
    ///
    /// Defaults to `true`. The probe writes U+2026 at the start of the current
    /// row, requests the cursor position, then erases the first two cells.
    /// Call the query on a blank row before drawing, or disable this option
    /// to preserve existing row content. The cursor stays at column zero.
    pub query_eaw_width: bool,
    /// Include Backarrow mode (DECBKM) in [`Program::query_capabilities`].
    ///
    /// Defaults to `false`. Initialization sends no queries.
    /// [`Program::observe_event`] applies recognized replies independently of
    /// this option, including replies to [`Program::request_mode`].
    pub query_backspace_mode: bool,
    /// Include the default foreground color in [`Program::query_capabilities`].
    ///
    /// Defaults to `false`.
    pub query_foreground_color: bool,
    /// Include the default background color in [`Program::query_capabilities`].
    ///
    /// Defaults to `false`.
    pub query_background_color: bool,
    /// Include the cursor color in [`Program::query_capabilities`].
    ///
    /// Defaults to `false`.
    pub query_cursor_color: bool,
    /// Include these palette indices in [`Program::query_capabilities`].
    ///
    /// Defaults to an empty list. Queries follow the supplied order.
    pub query_palette_colors: Vec<u8>,
    /// Include OSC 7501 support in [`Program::query_capabilities`].
    ///
    /// Defaults to `false`. Initialization sends no queries.
    /// [`Program::observe_event`] records support replies regardless of this
    /// option. Reports and record lifetime are independent of query selection.
    pub query_program_status: bool,
    /// How to read the ambiguous legacy keys.
    ///
    /// Defaults to [`empty`](DecoderFlags::empty). LF reads as Ctrl+J;
    /// [`DecoderFlags::LF_IS_ENTER`] selects Enter instead. See [`DecoderFlags`]
    /// for all mappings. Use [`Program::set_decoder_flags`] to change the
    /// active flags after initialization.
    pub legacy_keys: DecoderFlags,
}

bitflags! {
    /// Optional mouse tracking features layered on top of basic button
    /// tracking.
    ///
    /// When mouse tracking is enabled, button-event tracking (presses,
    /// releases, and drags) and SGR encoding are always requested; these flags
    /// add optional extras on top. An empty set ([`MouseTracking::empty()`])
    /// means basic tracking with no extras.
    ///
    /// Mouse tracking is turned *off* through [`Program::disable_mouse`] or by
    /// leaving [`ProgramOptions::mouse`] as `None`, not by an empty flag set.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
    pub struct MouseTracking: u8 {
        /// Report pointer motion with no button held (any-event tracking).
        /// Adds hover motion on terminals that support it.
        const MOTION = 1 << 0;
        /// Request pixel coordinates (SGR-pixel). Terminals that support it
        /// report pixels; the rest fall back to SGR cell coordinates.
        const PIXELS = 1 << 1;
    }
}

/// A progress indication reported to the terminal with `OSC 9;4`, shown in
/// the taskbar, tab, or window chrome by terminals that support it.
///
/// Set it with [`Program::set_progress_state`] and take it down with
/// [`Program::reset_progress_state`]. Percentages are clamped to `0..=100`
/// when emitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ProgressState {
    /// Determinate progress at the given percentage.
    Normal(u8),
    /// A failed operation, at the given percentage. Usually red.
    Error(u8),
    /// An operation needing attention, at the given percentage. Usually
    /// yellow. Named "paused" in ConEmu, which originated the sequence.
    Warning(u8),
    /// Work in progress of unknown duration. Usually a pulsing bar.
    Indeterminate,
}

impl ProgressState {
    /// Emit the `OSC 9;4` sequence for this state.
    fn write<W: Write>(self, w: &mut W) -> io::Result<()> {
        match self {
            ProgressState::Normal(p) => progress::write_set_progress_bar(w, p.into()),
            ProgressState::Error(p) => progress::write_set_error_progress_bar(w, p.into()),
            ProgressState::Warning(p) => progress::write_set_warning_progress_bar(w, p.into()),
            ProgressState::Indeterminate => w.write_all(progress::SET_INDETERMINATE_PROGRESS_BAR),
        }
    }
}

impl Default for ProgramOptions {
    fn default() -> Self {
        Self {
            bracketed_paste: true,
            mouse: None,
            color_profile: None,
            prefer_grapheme_clusters: true,
            prefer_in_band_resize: true,
            prefer_synchronized_output: true,
            prefer_kitty_keyboard: Some(KittyKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES),
            query_eaw_width: true,
            query_backspace_mode: false,
            query_foreground_color: false,
            query_background_color: false,
            query_cursor_color: false,
            query_palette_colors: Vec::new(),
            query_program_status: false,
            legacy_keys: DecoderFlags::empty(),
        }
    }
}

impl<I, O> Program<I, O>
where
    I: Input,
    O: Write,
{
    // --- The terminal ----------------------------------------------------

    /// Borrow the [`Terminal`] this program drives.
    ///
    /// Shared on purpose: the program keeps ownership, so its record of the
    /// modes and raw-mode state it emitted stays the authority for
    /// [`finish`](Self::finish). Everything the program itself changes has a
    /// method here. The borrow is not a seal, though. `Terminal::set_state`
    /// takes `&self`, so a caller holding this can still change raw mode
    /// behind the program's back, and the restore record will not know.
    pub fn terminal(&self) -> &Terminal<I, O> {
        &self.terminal
    }

    /// The environment the [`Terminal`] reads variables from.
    ///
    /// This is where the answers the terminal never sends live: `TERM`,
    /// `COLORTERM`, `TERM_PROGRAM`, and the rest. Shorthand for
    /// [`terminal().env()`](crate::terminal::Terminal::env), and the
    /// counterpart to [`capabilities`](Self::capabilities), which holds only
    /// what the terminal answered.
    pub fn env(&self) -> &dyn crate::terminal::Env {
        self.terminal.env()
    }

    // --- The screen ------------------------------------------------------

    /// Borrow the [`Screen`] this program renders with.
    pub fn screen(&self) -> &Screen<O> {
        &self.screen
    }

    /// Borrow the [`Screen`] mutably — this is how you draw.
    ///
    /// ```no_run
    /// # use uncurses::program::Program;
    /// # use uncurses::style::Style;
    /// # use uncurses::text::TextSurface;
    /// # fn main() -> std::io::Result<()> {
    /// # let mut program = Program::open()?;
    /// let screen = program.screen_mut();
    /// screen.set_str((0, 0), "hello", Style::default());
    /// screen.render()?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// Drawing is the expected use. The screen's *render properties* are also
    /// reachable here, and setting one directly moves only how frames are
    /// drawn — it emits no mode, so the terminal never hears about it. Prefer
    /// the program's own [`enter_alt_screen`](Self::enter_alt_screen),
    /// [`hide_cursor`](Self::hide_cursor), and
    /// [`enable_grapheme_clusters`](Self::enable_grapheme_clusters), which
    /// emit the mode *and* move the property together. Teardown follows what
    /// this program emitted, so a property changed behind its back is not
    /// undone by [`finish`](Self::finish) and does not survive a
    /// [`pause`](Self::pause) / [`resume`](Self::resume) round trip.
    pub fn screen_mut(&mut self) -> &mut Screen<O> {
        &mut self.screen
    }

    // --- Event delegates -------------------------------------------------

    /// Return the event source's current legacy decoder flags.
    ///
    /// See [`DecoderFlags`] for the available key mappings.
    pub fn decoder_flags(&self) -> DecoderFlags {
        self.source.lock().unwrap().decoder_flags()
    }

    /// Set the legacy decoder flags for subsequent input decoding.
    ///
    /// Already-decoded events keep their values, including events returned
    /// through [`unread_event`](Self::unread_event). This updates the shared
    /// [`EventSource`] and leaves [`ProgramOptions::legacy_keys`] unchanged.
    /// Terminal modes remain unchanged.
    pub fn set_decoder_flags(&mut self, flags: DecoderFlags) {
        self.source.lock().unwrap().set_decoder_flags(flags);
    }

    /// Drive the input source for up to `timeout`, returning whether any
    /// event became available. See [`EventSource::poll`].
    pub fn poll_event(&self, timeout: Option<Duration>) -> io::Result<bool> {
        if !self.unread.is_empty() {
            return Ok(true);
        }
        let ready = self.source.lock().unwrap().poll(timeout)?;
        Ok(ready)
    }

    /// Take the next queued event without reading more input.
    /// Returns `Ok(None)` when the queue is empty. See [`EventSource::try_read`].
    ///
    /// Calls [`observe_event`](Self::observe_event) for events from the source.
    /// Observation can enable preferred terminal modes and flush output.
    /// Events returned through [`unread_event`](Self::unread_event) are already
    /// observed.
    ///
    /// # Errors
    ///
    /// Returns any error from [`observe_event`](Self::observe_event), including
    /// output errors. The event has already been removed from the queue.
    pub fn try_read_event(&mut self) -> io::Result<Option<Event>> {
        if let Some(event) = self.unread.pop_front() {
            return Ok(Some(event));
        }
        let Some(event) = self.source.lock().unwrap().try_read() else {
            return Ok(None);
        };
        self.observe_event(&event)?;
        Ok(Some(event))
    }

    /// Block until the next event, tracking capabilities as it passes
    /// through. See [`EventSource::read`].
    pub fn read_event(&mut self) -> io::Result<Event> {
        if let Some(event) = self.unread.pop_front() {
            return Ok(event);
        }
        let event = self.source.lock().unwrap().read()?;
        self.observe_event(&event)?;
        Ok(event)
    }

    /// Return an event to the front of the input queue, so the next
    /// [`read_event`](Self::read_event) / [`try_read_event`](Self::try_read_event)
    /// yields it before anything already queued. Restore a batch in original
    /// order by unreading in reverse.
    ///
    /// The event was observed on its way out and is deliberately not observed
    /// again on the way back in: a reply counts once, and observing it twice
    /// would match it against two of the requests still in flight. These
    /// events are therefore held by the program, not returned to the shared
    /// [`EventSource`] — use [`EventSource::unread`] through
    /// [`event_source`](Self::event_source) for events the program never saw.
    pub fn unread_event(&mut self, event: Event) {
        self.unread.push_front(event);
    }

    /// A shared handle to the input source behind
    /// [`read_event`](Self::read_event) and friends, for driving input from a
    /// separate reader over the same decoder rather than a second one racing
    /// the same file descriptor.
    ///
    /// The main use is async input: build an
    /// [`EventStream`](crate::event::EventStream) with
    /// [`EventStream::from_shared`](crate::event::EventStream::from_shared) from
    /// this handle and poll it on your executor.
    ///
    /// Events taken this way bypass the program, so capability tracking does
    /// not run on them — feed each one to
    /// [`observe_event`](Self::observe_event) yourself.
    ///
    /// Sharing one source between a live reader and the program's own
    /// [`read_event`](Self::read_event) is best-effort: an event goes to
    /// whichever consumer drains it first, so pick one reader in steady state.
    pub fn event_source(&self) -> Arc<Mutex<EventSource<I>>> {
        Arc::clone(&self.source)
    }

    /// Build an async [`EventStream`](crate::event::EventStream) over this
    /// program's input, for reading events with `events.next().await` inside a
    /// `select!` on any executor. The stream shares the program's decoder, so
    /// it does not race a second reader on the same file descriptor.
    ///
    /// The stream hands back events directly, so — unlike
    /// [`read_event`](Self::read_event) — capability tracking does not run.
    /// Pass each event to [`observe_event`](Self::observe_event) to keep it
    /// alive. Read through the stream *or* through `read_event` in steady
    /// state, not both at once: a shared source hands each event to whichever
    /// consumer drains it first.
    #[cfg(feature = "async")]
    pub fn event_stream(&self) -> crate::event::EventStream<I>
    where
        I: 'static,
    {
        crate::event::EventStream::from_shared(Arc::clone(&self.source))
    }

    // --- Capabilities and geometry ---------------------------------------

    /// What the terminal has told us about itself so far, as the replies
    /// themselves rather than a summary. Empty until the terminal has answered
    /// something, whichever way the question was put:
    /// [`query_capabilities`](Self::query_capabilities), an individual
    /// `request_*` method, or a report the terminal sends unprompted, such as a
    /// color-scheme change under DEC mode 2031.
    pub fn capabilities(&self) -> &Capabilities {
        &self.caps
    }

    /// Borrow the session choices tracked at this point in event processing.
    ///
    /// Clone this value for an owned snapshot. Reading it sends no output and
    /// waits for no input. Use [`capabilities`](Self::capabilities) for the
    /// terminal's reported state.
    pub fn state(&self) -> &State {
        &self.state
    }

    /// Last observed full terminal size in cells, or `None` before the first
    /// observation. This is the whole terminal, which inline differs from the
    /// managed area returned by [`Screen::size`].
    pub fn window_cells(&self) -> Option<Size> {
        self.window_cells
    }

    /// Last observed full terminal size in pixels, or `None` when the
    /// terminal has not reported one.
    pub fn window_pixels(&self) -> Option<Size> {
        self.window_pixels
    }

    /// Size of one character cell in pixels, or `None` when the terminal has
    /// reported nothing to derive it from.
    ///
    /// Prefers the terminal's own `CSI 16 t` reply (see
    /// [`request_cell_pixel_size`](Self::request_cell_pixel_size)) and
    /// otherwise divides [`window_pixels`](Self::window_pixels) by
    /// [`window_cells`](Self::window_cells), which only approximates it: the
    /// window pixel size includes any padding the terminal draws around the
    /// grid, so the quotient can be a pixel or two short.
    ///
    /// The `CSI 16 t` value is the last one the terminal reported, and it is
    /// kept until another reply replaces it. A font-size change resizes the
    /// cell without any reply, so call
    /// [`request_cell_pixel_size`](Self::request_cell_pixel_size) again after
    /// a resize to refresh it.
    pub fn cell_pixels(&self) -> Option<Size> {
        if let Some(cell) = self.cell_pixels.filter(|c| c.width > 0 && c.height > 0) {
            return Some(cell);
        }
        let pixels = self.window_pixels?;
        let cells = self.window_cells?;
        if cells.width == 0 || cells.height == 0 {
            return None;
        }
        let cell = Size::new(pixels.width / cells.width, pixels.height / cells.height);
        (cell.width > 0 && cell.height > 0).then_some(cell)
    }

    /// The terminal's self-reported name from its XTVERSION reply (e.g.
    /// `"XTerm(380)"`), or `None` when it has not answered. Shorthand for
    /// [`Capabilities::terminal_name`].
    pub fn terminal_name(&self) -> Option<&str> {
        self.caps.terminal_name()
    }

    /// Convert a mouse event carrying pixel coordinates into cell
    /// coordinates, using [`cell_pixels`](Self::cell_pixels). Returns `None`
    /// when the cell size is unknown. It is not refreshed on its own: call
    /// [`request_cell_pixel_size`](Self::request_cell_pixel_size) at startup,
    /// and again after a resize or a font-size change.
    pub fn mouse_pixels_to_cells(&self, mouse: crate::event::Mouse) -> Option<crate::event::Mouse> {
        // A cell size the terminal reported is exact, so dividing by it lands
        // in the right cell. The derived one is a truncated quotient and is
        // narrower than the real cell whenever the pixel size is not an exact
        // multiple of the grid, so dividing by that drifts right across the
        // row and runs off the end. Scale across the grid in that case.
        if let Some(cell) = self.cell_pixels.filter(|c| c.width > 0 && c.height > 0) {
            return Some(crate::event::Mouse::new(
                mouse.x / cell.width,
                mouse.y / cell.height,
                mouse.button,
                mouse.modifiers,
            ));
        }
        let pixels = self.window_pixels?;
        let cells = self.window_cells?;
        if pixels.width == 0 || pixels.height == 0 || cells.width == 0 || cells.height == 0 {
            return None;
        }
        Some(crate::event::mouse_pixel_to_cell(
            mouse,
            pixels.width,
            pixels.height,
            cells.width,
            cells.height,
        ))
    }

    /// The tracked physical screen coordinate of the managed area's top-left
    /// cell. Always `(0, 0)` in fullscreen. Inline it holds whatever the last
    /// [`request_origin`](Self::request_origin) reply reported, and stays at
    /// `(0, 0)` until you make that call.
    pub fn origin(&self) -> Position {
        if self.screen.fullscreen() {
            Position::ORIGIN
        } else {
            self.origin
        }
    }

    /// Translate a mouse event's screen coordinates into coordinates relative
    /// to the managed area, by subtracting the tracked [`origin`](Self::origin).
    /// A no-op in fullscreen, where the origin is `(0, 0)`, and inline until
    /// [`request_origin`](Self::request_origin) has answered.
    pub fn mouse_to_origin(&self, mouse: crate::event::Mouse) -> crate::event::Mouse {
        let origin = self.origin();
        crate::event::Mouse::new(
            mouse.x.saturating_sub(origin.x),
            mouse.y.saturating_sub(origin.y),
            mouse.button,
            mouse.modifiers,
        )
    }

    /// Cache a fresh terminal size. Pure bookkeeping: nothing is written, and
    /// the pixel dimensions are only updated when the size carried them. Some
    /// platforms (the Windows console) report cell sizes only, leaving
    /// [`window_pixels`](Self::window_pixels) at its last known value; call
    /// [`request_window_pixel_size`](Self::request_window_pixel_size) to
    /// refresh it.
    fn cache_window_size(&mut self, ws: crate::terminal::Winsize) {
        self.window_cells = Some(Size::new(ws.col, ws.row));
        if ws.xpixel > 0 && ws.ypixel > 0 {
            self.window_pixels = Some(Size::new(ws.xpixel, ws.ypixel));
        }
    }

    /// Clip a queried origin so the whole managed area stays on screen: when
    /// the area is shorter than the terminal, its top row sits no lower than
    /// `terminal_height - area_height`.
    fn clip_origin(&self, pos: Position) -> Position {
        let height = self.screen.size().height;
        let terminal_height = self.window_cells.map_or(height, |s| s.height);
        let max_y = terminal_height.saturating_sub(height);
        Position::new(pos.x, pos.y.min(max_y))
    }

    /// Apply an event to the program's capability tracking. The event is
    /// inspected, never consumed.
    ///
    /// [`read_event`](Self::read_event) and
    /// [`try_read_event`](Self::try_read_event) call this for you — you only
    /// need it when you take events from somewhere else, namely the async
    /// [`event_stream`](Self::event_stream) or a shared
    /// [`event_source`](Self::event_source).
    ///
    /// Observe each event exactly once. A second call on an event a read
    /// already observed is not harmless: replies are matched against the
    /// requests still in flight, so observing one reply twice consumes two
    /// requests and the answer to the second goes unrecorded.
    ///
    /// Capability-report replies to the queries you fire with
    /// [`query_capabilities`](Self::query_capabilities) and the individual
    /// `request_*` methods are recorded into
    /// [`capabilities`](Self::capabilities), window-size reports update
    /// [`window_cells`](Self::window_cells) /
    /// [`window_pixels`](Self::window_pixels), and the render-affecting
    /// reports are applied to the [`Screen`].
    ///
    /// A reply is recorded when it says what it is about: a mode report
    /// carries its mode, an XTGETTCAP reply its capability names, a palette
    /// reply its index. A DECRPSS setting report
    /// ([`Event::SettingReport`]) is identified by the DECRQSS request that
    /// provoked it, and that request is yours, so the report is delivered to
    /// you to match against what you asked.
    ///
    /// Observing is otherwise passive, with one class of exception: a mode
    /// report proving support for grapheme clusters, in-band resize, or Kitty
    /// keyboard enhancements applies the matching [`ProgramOptions`]
    /// preference, which writes to the terminal. That adoption happens only
    /// while the application has taken no position of its own. Calling
    /// [`set_kitty_keyboard`](Self::set_kitty_keyboard) or the mode's `enable_*`
    /// or `disable_*` method settles it for good, and
    /// adoption itself counts as settling it. So each mode is adopted at most
    /// once, and never against an explicit choice.
    ///
    /// Observing never queries. Nothing here asks the terminal a question, so
    /// no reply appears on the event stream that the application did not ask
    /// for. Values the terminal only reports on request, such as the pixel
    /// sizes and the inline [`origin`](Self::origin), go stale until you call
    /// the matching `request_*` method.
    ///
    /// ```ignore
    /// // Async loop: the stream bypasses the program, so observe explicitly.
    /// use tokio_stream::StreamExt;
    ///
    /// let mut events = program.event_stream();
    /// while let Some(ev) = events.next().await {
    ///     let ev = ev?;
    ///     program.observe_event(&ev)?;
    ///     // ... handle ev ...
    ///     program.screen_mut().render()?;
    /// }
    /// ```
    pub fn observe_event(&mut self, event: &Event) -> io::Result<()> {
        use crate::ansi::mode::Mode;
        self.reconcile_consumed_replies();
        match *event {
            Event::ModeReport { mode, setting } => {
                // Record every report, including "not recognized": a definite
                // no is information an app may want, and is not the same as
                // the terminal staying silent.
                self.caps.modes.insert(mode, setting);
                if mode == Mode::BACKARROW_KEY && setting.is_recognized() {
                    self.source
                        .lock()
                        .unwrap()
                        .set_backspace_mode(setting.is_set());
                }
                // Adopt a preferred mode only while the application has taken
                // no position on it. Calling enable_* or disable_* records the
                // position, and adopting records it too, so a mode is adopted
                // at most once and an explicit choice is never overridden --
                // including one made before the terminal ever reported, when
                // the mode field alone still reads as its default. The
                // caller's options are only read, never rewritten.
                if setting.is_available() && !self.state.chosen.contains(&mode) {
                    match mode {
                        // Render-affecting and free to adopt: the screen emits
                        // the 2026 markers per frame, so knowing the terminal
                        // understands them is all it takes. Turn it off for the
                        // session with `prefer_synchronized_output`, or per
                        // frame with [`Screen::set_synchronized_output`].
                        Mode::SYNCHRONIZED_OUTPUT if !self.synchronized_output_discovered => {
                            if self.options.prefer_synchronized_output {
                                self.screen.set_synchronized_output(true);
                            }
                            self.synchronized_output_discovered = true;
                        }
                        Mode::UNICODE_CORE if self.options.prefer_grapheme_clusters => {
                            self.enable_grapheme_clusters()?;
                        }
                        Mode::IN_BAND_RESIZE if self.options.prefer_in_band_resize => {
                            self.enable_in_band_resize()?;
                        }
                        _ => {}
                    }
                }
            }
            Event::KittyKeyboardEnhancements(flags) => {
                self.caps.kitty_keyboard = Some(flags);
                if !self.state.kitty_keyboard_chosen
                    && let Some(preferred) = self.options.prefer_kitty_keyboard
                {
                    self.set_kitty_keyboard(Some(preferred))?;
                }
            }
            // Any modifyOtherKeys report (`CSI > 4 ; n m`) answers our
            // query, so a reply means the terminal recognizes the feature.
            Event::ModifyOtherKeys(mode) => self.caps.modify_other_keys = Some(mode),
            Event::PrimaryDeviceAttributes(ref attrs) => {
                // Stored unparsed: the attribute numbers are a terminal-author
                // extension point, so callers test the ones they care about.
                self.caps.primary_device_attributes = Some(attrs.clone());
                let reply = self
                    .expected_replies
                    .lock()
                    .unwrap()
                    .primary_da_replies
                    .pop_front();
                if let Some((unanswered, owner)) = reply {
                    for owner in unanswered {
                        self.apply_or_defer_reply(owner, ConsumedReply::UnansweredCursorPosition);
                    }
                    if let Some(owner) = owner {
                        self.apply_or_defer_reply(owner, ConsumedReply::PrimaryDeviceAttributes);
                    }
                }
            }
            Event::SecondaryDeviceAttributes(ref attrs) => {
                self.caps.secondary_device_attributes = Some(attrs.clone());
            }
            Event::TertiaryDeviceAttributes(ref id) => {
                self.caps.tertiary_device_attributes = Some(id.clone());
            }
            Event::TerminalName(ref report) => {
                self.caps.terminal_name = Some(report.clone());
            }
            // A graphics response is the Kitty protocol's own support test:
            // terminals that do not implement it stay silent.
            Event::KittyGraphics { .. } => self.caps.kitty_graphics = true,
            Event::DragDrop { ref options, .. }
                if options
                    .iter()
                    .any(|(key, value)| key == "t" && value == "q") =>
            {
                self.caps.drag_drop = true;
            }
            Event::ProgramStatus(ref report) => {
                self.caps.program_status = Some(report.clone());
            }
            // The terminal's own colors, as distinct from the overrides the
            // facade installs (tracked in `state`).
            Event::ForegroundColor(color) => self.caps.foreground_color = Some(color),
            Event::BackgroundColor(color) => self.caps.background_color = Some(color),
            Event::CursorColor(color) => self.caps.cursor_color = Some(color),
            Event::PaletteColor { index, color } => {
                self.caps.palette.insert(index, color);
            }
            // Mode 2031 keeps sending these as the scheme changes, so the
            // record is the current scheme rather than a one-time answer.
            Event::ColorScheme(scheme) => self.caps.color_scheme = Some(scheme),
            // Cache the full terminal size as it changes. Refitting the
            // managed area is left to the app (call autoresize() as desired).
            Event::Resize(ws) => {
                self.cache_window_size(ws);
            }
            Event::WindowCellSize { width, height } => {
                self.window_cells = Some(Size::new(width, height));
            }
            Event::WindowPixelSize { width, height } => {
                self.window_pixels = Some(Size::new(width, height));
            }
            Event::CellPixelSize { width, height } => {
                self.cell_pixels = Some(Size::new(width, height));
            }
            Event::CursorPosition { .. } => {
                let reply = self
                    .expected_replies
                    .lock()
                    .unwrap()
                    .cursor_replies
                    .pop_front();
                match reply {
                    Some((Some(owner), position)) => {
                        self.apply_or_defer_reply(owner, ConsumedReply::CursorPosition(position));
                    }
                    Some((None, _)) | None => {
                        if matches!(
                            self.pending_queries.front(),
                            Some(PendingQuery::ExtendedCursorPosition)
                        ) {
                            self.pending_queries.pop_front();
                        }
                    }
                }
            }
            Event::Termcap {
                recognized,
                ref entries,
            } => {
                // A failure reply echoes the requested names, so it is
                // recorded as an explicit "not supported" rather than
                // dropped.
                for (name, value) in entries {
                    self.caps.termcap.insert(
                        name.clone(),
                        recognized.then(|| value.clone().unwrap_or_default()),
                    );
                }
                // A truecolor capability upgrades the renderer's profile.
                // The profile, not this record, is the answer to "can I send
                // 24-bit color": the environment can establish it just as
                // well, without any terminal reply to record here.
                if self.caps.supports_termcap("RGB") || self.caps.supports_termcap("Tc") {
                    self.screen
                        .set_color_profile(crate::color::Profile::TrueColor);
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn apply_cursor_position(&mut self, position: Position) {
        let Some(index) = self.pending_queries.iter().position(|query| {
            matches!(
                query,
                PendingQuery::CursorPosition | PendingQuery::Origin | PendingQuery::EawWidth
            )
        }) else {
            return;
        };
        match self.pending_queries.remove(index) {
            Some(PendingQuery::Origin) => self.origin = self.clip_origin(position),
            Some(PendingQuery::EawWidth) => {
                // CPR coordinates are zero-based, so x is the measured
                // advance from the carriage return.
                if matches!(position.x, 1 | 2) {
                    self.caps.eaw_width = Some(position.x as u8);
                    self.screen.set_ambiguous_wide(position.x == 2);
                }
            }
            _ => {}
        }
    }

    fn apply_or_defer_reply(&mut self, owner: u64, reply: ConsumedReply) {
        if owner == self.reply_owner {
            self.apply_consumed_reply(reply);
        } else {
            let mut replies = self.expected_replies.lock().unwrap();
            if replies.active_owners.contains(&owner) {
                replies.consumed_replies.push_back((owner, reply));
            }
        }
    }

    fn apply_consumed_reply(&mut self, reply: ConsumedReply) {
        match reply {
            ConsumedReply::CursorPosition(position) => self.apply_cursor_position(position),
            ConsumedReply::UnansweredCursorPosition => {
                if let Some(index) = self.pending_queries.iter().position(|query| {
                    matches!(
                        query,
                        PendingQuery::CursorPosition
                            | PendingQuery::Origin
                            | PendingQuery::EawWidth
                    )
                }) {
                    self.pending_queries.remove(index);
                }
            }
            ConsumedReply::PrimaryDeviceAttributes => {
                if let Some(end) = self
                    .pending_queries
                    .iter()
                    .position(|query| *query == PendingQuery::PrimaryDeviceAttributes)
                {
                    self.pending_queries.drain(..=end);
                }
            }
        }
    }

    fn reconcile_consumed_replies(&mut self) {
        let consumed = {
            let mut replies = self.expected_replies.lock().unwrap();
            let mut consumed = Vec::new();
            let mut index = 0;
            while index < replies.consumed_replies.len() {
                if replies.consumed_replies[index].0 == self.reply_owner {
                    let (_, reply) = replies.consumed_replies.remove(index).unwrap();
                    consumed.push(reply);
                } else {
                    index += 1;
                }
            }
            consumed
        };
        for reply in consumed {
            self.apply_consumed_reply(reply);
        }
    }

    fn track_query(&mut self, query: PendingQuery) {
        self.reconcile_consumed_replies();
        let expected = match query {
            PendingQuery::CursorPosition | PendingQuery::Origin | PendingQuery::EawWidth => {
                Some(ExpectedReply::CursorPosition)
            }
            PendingQuery::PrimaryDeviceAttributes => Some(ExpectedReply::PrimaryDeviceAttributes),
            PendingQuery::ExtendedCursorPosition => None,
        };
        if let Some(expected) = expected {
            self.expected_replies
                .lock()
                .unwrap()
                .expected
                .push_back((expected, self.reply_owner));
        }
        self.pending_queries.push_back(query);
    }

    /// Enable [`TABS`](Optimizations::TABS) and [`BS`](Optimizations::BS),
    /// the two optimizations raw mode makes safe: `\t` and `\x08` now
    /// reach the terminal intact instead of being rewritten on the way.
    ///
    /// On Unix raw mode clears `OPOST`, disabling output processing
    /// wholesale, so the kernel can no longer expand `\t` into spaces. On
    /// Windows it enables virtual-terminal processing, which is the same
    /// bargain. So this reads no terminal state: `make_raw` returning
    /// `Ok` *is* the answer, and no `$TERM` baseline carries either flag,
    /// so a program that never enters raw mode emits escape sequences
    /// instead.
    ///
    /// [`ONLCR`](Optimizations::ONLCR) is deliberately untouched. Raw
    /// mode makes it false, but it is opt-in: a caller who set it knows
    /// something about their output path that we do not, and clobbering
    /// that is worse than the bytes it would save.
    ///
    /// Runs after every successful `make_raw`, including
    /// [`resume`](Self::resume), since whatever ran while paused may have
    /// put the terminal back into cooked mode.
    #[cfg(any(unix, windows))]
    fn enable_tabs_and_bs(&mut self) {
        let opts = self.screen.optimizations().with_tabs(true).with_bs(true);
        self.screen.set_optimizations(opts);
    }

    /// Whether the host is Apple's `Terminal.app`, which does not support
    /// most of the queried features and mishandles the queries themselves.
    fn is_apple_terminal(&self) -> bool {
        self.terminal.get_env("TERM_PROGRAM").as_deref() == Some("Apple_Terminal")
    }

    /// The major version of Apple's `Terminal.app`, parsed from
    /// `TERM_PROGRAM_VERSION` (e.g. `"470"` or `"470.1"` yield `470`).
    /// `None` when the variable is absent or not numeric.
    fn apple_terminal_version(&self) -> Option<u32> {
        let raw = self.terminal.get_env("TERM_PROGRAM_VERSION")?;
        raw.split('.').next()?.trim().parse().ok()
    }

    /// Apply the explicit profile or detect one from the environment.
    /// The caller supplies output terminal status because its handle bounds
    /// live on `init_with`.
    fn apply_color_profile(&mut self, is_tty: bool) {
        let profile = self
            .options
            .color_profile
            .unwrap_or_else(|| Profile::detect_from(self.terminal.env(), is_tty));
        self.screen.set_color_profile(profile);
    }

    /// Reconcile the terminal's hardware tab stops with the every-eight
    /// columns layout the renderer assumes. A prior program may have left
    /// arbitrary stops behind, which would make the `HT` (`\t`) moves the
    /// cursor planner emits land on the wrong columns. Modern terminals
    /// reset in one cursor-safe write via DECST8C; the rest get the
    /// portable TBC-then-HTS fallback. Staged and flushed so it reaches
    /// the terminal even when capability queries are disabled.
    ///
    /// Runs whether or not `TABS` is set: the stops belong to the
    /// terminal, not to our willingness to use them, so turning `TABS` on
    /// later must not find them unknown.
    fn reset_tab_stops(&mut self) -> io::Result<()> {
        if Optimizations::supports_decst8c(self.terminal.env()) {
            self.screen
                .write_all(crate::ansi::screen::SET_TAB_EVERY_8_COLUMNS)?;
        } else {
            let width = self.screen.size().width;
            crate::ansi::screen::write_reset_tab_stops_every_8(&mut self.screen, width)?;
        }
        self.screen.flush()
    }

    /// Reset LNM (ANSI mode 20) so a `\n` moves the cursor down without
    /// touching the column.
    ///
    /// The cursor planner emits a bare `\n` for downward moves and, unless
    /// [`Optimizations::ONLCR`] says the host's line discipline expands it,
    /// carries the column across unchanged. A terminal left in LNM by a prior
    /// program breaks that assumption on the terminal's side of the wire:
    /// LNM makes a *received* LF return to column 1, so every horizontal leg
    /// planned after a `\n` starts from a column the cursor is not in.
    ///
    /// No query first. LNM reset is the documented default — the VT510
    /// manual asks that it be kept reset — so there is nothing to learn from
    /// asking, and this follows [`reset_tab_stops`](Self::reset_tab_stops) in
    /// imposing the state the planner assumes rather than trusting what it
    /// inherited. Reset on every raw-mode entry, since a program run during a
    /// [`pause`](Self::pause) can set it while we are not looking.
    ///
    /// Staged and flushed so it reaches the terminal even when capability
    /// queries are disabled.
    fn reset_lnm(&mut self) -> io::Result<()> {
        mode::Mode::LINE_FEED_NEW_LINE.reset(&mut self.screen)?;
        self.screen.flush()
    }

    /// Hand the terminal back: reset every staged mode and the managed area to defaults, and flush. The
    /// caller restores the saved raw-mode state afterward.
    fn teardown(&mut self) -> io::Result<()> {
        self.reset()?;
        self.screen.flush()
    }
}

fn next_reply_owner(expected_replies: &ExpectedReplies) -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let owner = NEXT.fetch_add(1, Ordering::Relaxed);
    expected_replies.lock().unwrap().active_owners.insert(owner);
    owner
}

impl<I, O> Program<I, O>
where
    I: Input + Copy,
    O: Write + Copy,
{
    /// Build the screen and input source without changing the terminal.
    fn with_render(terminal: Terminal<I, O>, size: (u16, u16)) -> io::Result<Self> {
        let source = Arc::new(Mutex::new(EventSource::new(terminal.input())?));
        Ok(Self::render_with_source(terminal, size, source))
    }

    fn render_with_source(
        terminal: Terminal<I, O>,
        size: (u16, u16),
        source: Arc<Mutex<EventSource<I>>>,
    ) -> Self {
        let env = terminal.env();
        // Provisional profile; init_with reapplies it with the real
        // output-is-tty signal via apply_color_profile.
        let color_profile = Profile::detect_from(env, true);
        let optimizations = Optimizations::from_env(env);
        let mut screen = Screen::new(terminal.output(), size);
        screen.set_color_profile(color_profile);
        screen.set_optimizations(optimizations);

        let expected_replies = source.lock().unwrap().expected_replies();
        let reply_owner = next_reply_owner(&expected_replies);
        #[cfg(windows)]
        let source_waker = source.lock().unwrap().waker();
        Self {
            terminal,
            screen,
            source,
            #[cfg(windows)]
            source_waker,
            unread: VecDeque::new(),
            state: state::State::default(),
            synchronized_output_discovered: false,
            caps: Capabilities::default(),
            options: ProgramOptions::default(),
            window_cells: None,
            window_pixels: None,
            cell_pixels: None,
            origin: Position::ORIGIN,
            pending_queries: VecDeque::new(),
            expected_replies,
            reply_owner,
        }
    }

    /// Probe the terminal for its capabilities, then flush.
    ///
    /// A [`Program`] never queries the terminal on its own — call this when
    /// you want [`capabilities`](Self::capabilities) populated. It writes the
    /// default query set (East Asian Ambiguous width, Kitty keyboard, the
    /// DECRQM modes behind [`Capabilities`], XTVERSION, xterm modifyOtherKeys,
    /// and — when the environment did not already imply true color —
    /// XTGETTCAP `RGB`/`Tc`),
    /// then the optional queries selected in [`ProgramOptions`], then `extra`,
    /// then a Primary DA request.
    ///
    /// `extra` is written verbatim, so it can carry any additional query
    /// escapes you want answered under the same Primary DA terminator. Pass
    /// `&[]` for none.
    ///
    /// The width probe emits `CR`, writes U+2026, requests CPR, then emits
    /// `CR` and `ECH 2`. It erases the first two cells of the current row
    /// and leaves the cursor at column zero. Use a blank row before drawing,
    /// or set [`ProgramOptions::query_eaw_width`] to `false` to preserve it.
    /// Terminals narrower than three columns skip the probe to avoid wrapping.
    /// A width of one or two columns updates [`Capabilities::eaw_width`] and
    /// [`Screen::set_ambiguous_wide`]. Rewrite existing text after a policy change.
    /// Cursor reports from `extra` remain ordinary events; use the program's
    /// cursor request methods when other cursor queries are outstanding.
    /// While a standard cursor reply is pending, the decoder treats its
    /// first-row sequence as CPR rather than a modified F3 key.
    ///
    /// The DECRQM, XTVERSION, and XTGETTCAP queries are skipped on Apple's
    /// `Terminal.app`, which mishandles them. Nothing is recorded in their
    /// place: [`capabilities`](Self::capabilities) keeps reporting only what
    /// the terminal actually said. Its known direct-color support is applied
    /// to the renderer's color profile alone.
    ///
    /// # Draining the replies is yours
    ///
    /// This method only *writes*. The replies arrive asynchronously as
    /// ordinary events, and reading them is the caller's job — nothing here
    /// waits. Primary DA is sent last precisely so its reply terminates the
    /// stream: read events until [`Event::PrimaryDeviceAttributes`] lands and
    /// every earlier reply has necessarily arrived, at which point
    /// [`capabilities`](Self::capabilities) is complete.
    ///
    /// If you never read that far, the unread replies are still sitting in the
    /// input buffer when you restore the terminal, and the shell will see them
    /// as typed input. A terminal that answers nothing never sends the Primary
    /// DA reply either, so bound the wait yourself with
    /// [`poll_event`](Self::poll_event).
    ///
    /// ```no_run
    /// # use uncurses::{program::Program, event::Event};
    /// # use std::time::{Duration, Instant};
    /// # fn main() -> std::io::Result<()> {
    /// let mut program = Program::stdio()?;
    /// program.init()?;
    /// program.query_capabilities(&[])?;
    ///
    /// let deadline = Instant::now() + Duration::from_millis(300);
    /// while let Some(timeout) = deadline.checked_duration_since(Instant::now()) {
    ///     if !program.poll_event(Some(timeout))? {
    ///         break;
    ///     }
    ///     if matches!(program.try_read_event()?, Some(Event::PrimaryDeviceAttributes(_))) {
    ///         break;
    ///     }
    /// }
    /// let caps = program.capabilities();
    /// # program.finish()
    /// # }
    /// ```
    ///
    /// [`Event::PrimaryDeviceAttributes`]: crate::event::Event::PrimaryDeviceAttributes
    pub fn query_capabilities(&mut self, extra: &[u8]) -> io::Result<()> {
        use crate::ansi::color;
        use crate::ansi::ctrl::{REQUEST_PRIMARY_DA, REQUEST_XTVERSION};
        use crate::ansi::kitty::REQUEST_KITTY_KEYBOARD;
        use crate::ansi::mode::Mode;
        use crate::ansi::termcap::write_xtgettcap;

        // The initial profile is already applied by init_with via
        // apply_color_profile; read it back to decide whether there is
        // headroom to upgrade via XTGETTCAP.
        let profile = self.screen.color_profile();

        if self.options.query_eaw_width
            && self.window_cells.unwrap_or(self.screen.size()).width >= 3
        {
            self.screen.write_all(b"\r\xe2\x80\xa6\x1b[6n\r\x1b[2X")?;
            if let Some(position) = self.screen.tracked_cursor() {
                self.screen.set_tracked_cursor(Position::new(0, position.y));
            }
            self.track_query(PendingQuery::EawWidth);
            self.screen.invalidate();
        }

        // Always-safe queries.
        self.screen.write_all(REQUEST_KITTY_KEYBOARD)?;

        if !self.is_apple_terminal() {
            for mode in [
                Mode::SYNCHRONIZED_OUTPUT,
                Mode::UNICODE_CORE,
                Mode::IN_BAND_RESIZE,
                Mode::VISIBILITY_REPORTS,
                Mode::MOUSE_NORMAL,
                Mode::MOUSE_BUTTON,
                Mode::MOUSE_ANY,
                Mode::MOUSE_SGR,
                Mode::MOUSE_SGR_PIXEL,
            ] {
                mode.request(&mut self.screen)?;
            }
            if self.options.query_backspace_mode {
                Mode::BACKARROW_KEY.request(&mut self.screen)?;
            }
            self.screen.write_all(REQUEST_XTVERSION)?;
            self.screen
                .write_all(crate::ansi::xterm::QUERY_MODIFY_OTHER_KEYS)?;
            if profile < Profile::TrueColor {
                // One key per query: some terminals only answer the first
                // capability when several are batched in a single request.
                write_xtgettcap(&mut self.screen, &["RGB"])?;
                write_xtgettcap(&mut self.screen, &["Tc"])?;
            }
        } else {
            // Terminal.app gained direct-color support in the build shipped
            // with macOS Tahoe. It does not answer capability queries, so the
            // renderer is upgraded from the version alone; `capabilities()`
            // keeps reporting only what the terminal actually said.
            if profile < Profile::TrueColor
                && self.apple_terminal_version().is_some_and(|v| v >= 470)
            {
                self.screen.set_color_profile(Profile::TrueColor);
            }
        }

        if self.options.query_foreground_color {
            self.screen.write_all(color::REQUEST_FOREGROUND_COLOR)?;
        }
        if self.options.query_background_color {
            self.screen.write_all(color::REQUEST_BACKGROUND_COLOR)?;
        }
        if self.options.query_cursor_color {
            self.screen.write_all(color::REQUEST_CURSOR_COLOR)?;
        }
        for &index in &self.options.query_palette_colors {
            color::write_request_palette_color(&mut self.screen, index)?;
        }
        if self.options.query_program_status {
            self.screen
                .write_all(crate::ansi::program_status::REQUEST_PROGRAM_STATUS)?;
        }

        self.screen.write_all(extra)?;
        self.screen.write_all(REQUEST_PRIMARY_DA)?;
        self.track_query(PendingQuery::PrimaryDeviceAttributes);
        self.screen.flush()
    }
}

impl<I, O> Program<I, O>
where
    I: Input + Copy,
    O: Write + Copy + AsTerminalHandle,
{
    /// Construct a program over `terminal` without touching the terminal:
    /// size the screen to it and create an [`EventSource`] on its input
    /// half. The terminal is left as-is; call [`Self::init`] to enter raw
    /// mode and begin a session.
    pub fn new(terminal: Terminal<I, O>) -> io::Result<Self> {
        let ws = terminal.get_window_size()?;
        Self::with_render(terminal, (ws.col, ws.row))
    }

    /// Construct a program over the same terminal input as a previous program.
    ///
    /// Use the previous program's [`Self::event_source`] to keep queued
    /// events and incomplete input sequences across a hand-off. The source
    /// must read from the same terminal as `terminal`. Pause the previous
    /// program first and resume it only after this program finishes: read
    /// from the shared source through one program at a time.
    ///
    /// Like [`Self::new`], this leaves the terminal modes unchanged.
    ///
    /// # Errors
    ///
    /// Returns an error if the terminal size cannot be read.
    ///
    /// ```no_run
    /// # fn main() -> std::io::Result<()> {
    /// use uncurses::{program::Program, terminal::Terminal};
    ///
    /// let mut main = Program::open()?;
    /// main.init()?;
    /// main.pause()?;
    /// let mut dialog = Program::with_event_source(Terminal::open()?, main.event_source())?;
    /// dialog.init()?;
    /// // Draw the dialog and read its input.
    /// dialog.finish()?;
    /// main.resume()?;
    /// main.finish()
    /// # }
    /// ```
    pub fn with_event_source(
        terminal: Terminal<I, O>,
        source: Arc<Mutex<EventSource<I>>>,
    ) -> io::Result<Self> {
        let ws = terminal.get_window_size()?;
        Ok(Self::render_with_source(terminal, (ws.col, ws.row), source))
    }

    /// Begin a session with the default [`ProgramOptions`]. See
    /// [`Self::init_with`].
    pub fn init(&mut self) -> io::Result<()> {
        self.init_with(ProgramOptions::default())
    }

    /// Begin a session: enter raw mode and apply the initialization settings
    /// from `options`. Store query choices and mode preferences for later use.
    ///
    /// The `query_*` options take effect when you call
    /// [`query_capabilities`](Self::query_capabilities).
    /// The `prefer_*` options apply when reported capabilities confirm mode support.
    ///
    /// Call once after [`Self::new`], before rendering.
    pub fn init_with(&mut self, options: ProgramOptions) -> io::Result<()> {
        self.options = options;
        // The decoder is the only thing that can act on this, and it is
        // behind the source, so the option is carried there as it is taken.
        #[cfg(windows)]
        lock_source_for_mode_change(&self.source, &self.source_waker)?
            .set_decoder_flags(self.options.legacy_keys);
        #[cfg(not(windows))]
        self.set_decoder_flags(self.options.legacy_keys);
        self.enter_raw_mode()?;
        self.enable_tabs_and_bs();
        self.reset_lnm()?;
        self.autoresize()?;
        // Apply the initial profile before any frame, including sessions
        // that skip capability discovery.
        let is_tty = self.terminal.is_terminal().1;
        self.apply_color_profile(is_tty);
        self.reset_tab_stops()?;
        if self.options.bracketed_paste {
            self.enable_bracketed_paste()?;
        }
        if let Some(tracking) = self.options.mouse {
            self.enable_mouse(tracking)?;
        }
        Ok(())
    }

    /// Query the current terminal window size through [`Terminal::get_window_size`].
    /// This is a live query; the cached
    /// [`window_cells`](Self::window_cells) /
    /// [`window_pixels`](Self::window_pixels) accessors return the
    /// last-observed values without I/O.
    pub fn get_window_size(&self) -> io::Result<crate::terminal::Winsize> {
        self.terminal.get_window_size()
    }

    /// Re-query the terminal size and resize the managed area to fit: the full
    /// terminal size when fullscreen, or the terminal width with the current
    /// managed height preserved when inline. Refreshes the cached
    /// [`window_cells`](Self::window_cells), and
    /// [`window_pixels`](Self::window_pixels) when the platform reports pixel
    /// dimensions. Nothing is asked of the terminal: this reads the size the
    /// operating system already knows. On platforms whose size query carries
    /// no pixel dimensions (the Windows console), refresh those with
    /// [`request_window_pixel_size`](Self::request_window_pixel_size).
    ///
    /// When the managed area already fits the queried size, this returns
    /// without resizing and without repainting, so it is safe to call on every
    /// resize report. Terminals send a report per pixel of a window drag while
    /// the cell grid only changes at cell boundaries, so most reports ask for a
    /// size the area already has. To re-establish the area whatever the size,
    /// call [`Screen::resize`](crate::screen::Screen::resize) instead.
    pub fn autoresize(&mut self) -> io::Result<()> {
        let Ok(ws) = self.terminal.get_window_size() else {
            // Keep the current size when the query fails rather than
            // collapsing the managed area to zero.
            return Ok(());
        };
        self.cache_window_size(ws);
        let height = match self.screen.fullscreen() {
            true => ws.row,
            false => self.screen.size().height,
        };
        // Terminals report resizes for changes that leave the cell grid alone
        // (a font change that keeps rows and columns, a window move on some
        // terminals). This runs on every one of them, and `Screen::resize`
        // repaints unconditionally, so skip the ones that change nothing
        // rather than flickering on each. A caller that wants the repaint
        // anyway calls `Screen::resize` directly.
        if self.screen.size() == crate::layout::Size::new(ws.col, height) {
            return Ok(());
        }
        self.screen.resize((ws.col, height));
        Ok(())
    }

    /// Consume the program and hand the terminal back to the shell: tear down
    /// every staged mode, reset the managed area, flush, and restore the
    /// terminal's prior state.
    ///
    /// The terminal state is restored even when the teardown writes fail, so a
    /// broken pipe cannot leave the terminal in raw mode. The teardown error is
    /// still returned.
    pub fn finish(mut self) -> io::Result<()> {
        self.pause()
    }

    /// Hand the terminal back to the shell without consuming the program,
    /// e.g. to run a child process. Re-enter with [`Self::resume`]. Like
    /// [`Self::finish`] but keeps the program so the session can continue, and
    /// likewise restores the terminal even when the teardown writes fail.
    pub fn pause(&mut self) -> io::Result<()> {
        // Restore even when teardown fails: the caller asked for the terminal
        // back, and a failed write to it is not a reason to keep it raw.
        let teardown = self.teardown();
        #[cfg(not(windows))]
        let restore = self.terminal.restore();
        #[cfg(windows)]
        let restore = {
            use windows_sys::Win32::System::Console::ENABLE_VIRTUAL_TERMINAL_INPUT;
            let source = Arc::clone(&self.source);
            let mut source = lock_source_for_mode_change(&source, &self.source_waker);
            let restore = self.terminal.restore_with_input(|mode| {
                if let Ok(source) = source.as_mut() {
                    source.set_vt_input(mode & ENABLE_VIRTUAL_TERMINAL_INPUT != 0);
                }
            });
            source.map(|_| ()).and(restore)
        };
        teardown.and(restore)
    }

    /// Re-acquire the terminal after a [`Self::pause`] or Unix `suspend`:
    /// re-enter raw mode, refit the managed area to the current viewport, re-apply
    /// the saved render state and modes, and force a full repaint.
    ///
    /// Re-enables [`TABS`](Optimizations::TABS) and
    /// [`BS`](Optimizations::BS) and resets the hardware tab stops, since
    /// whatever ran while paused may have disturbed both.
    pub fn resume(&mut self) -> io::Result<()> {
        self.reconcile_consumed_replies();
        self.enter_raw_mode()?;
        self.enable_tabs_and_bs();
        self.reset_lnm()?;
        self.autoresize()?;
        self.reset_tab_stops()?;
        self.restore()?;
        self.screen.invalidate();
        self.screen.flush()
    }

    fn enter_raw_mode(&mut self) -> io::Result<()> {
        #[cfg(windows)]
        let source = Arc::clone(&self.source);
        #[cfg(windows)]
        let mut source = lock_source_for_mode_change(&source, &self.source_waker)?;
        self.terminal.make_raw()?;
        #[cfg(windows)]
        source.set_vt_input(true);
        #[cfg(unix)]
        self.source
            .lock()
            .unwrap()
            .set_handle_resize(!self.state.in_band_resize);
        Ok(())
    }

    /// Suspend the process: [`pause`](Self::pause) the program, then stop
    /// the process with `SIGTSTP`. Returns once the process is
    /// foregrounded again; the caller should then call [`Self::resume`].
    #[cfg(unix)]
    pub fn suspend(&mut self) -> io::Result<()> {
        self.pause()?;
        // SAFETY: raise is async-signal-safe.
        unsafe { libc::raise(libc::SIGTSTP) };
        Ok(())
    }
}

#[cfg(any(windows, test))]
fn lock_source_for_mode_change<'a, I: Input>(
    source: &'a Mutex<EventSource<I>>,
    waker: &crate::event::Waker,
) -> io::Result<std::sync::MutexGuard<'a, EventSource<I>>> {
    // A retrying reader can consume a wake and keep or reacquire the lock.
    loop {
        match source.try_lock() {
            Err(std::sync::TryLockError::WouldBlock) => {
                waker.wake()?;
                std::thread::yield_now();
            }
            result => return Ok(result.unwrap()),
        }
    }
}

impl Program<crate::terminal::Stdin, crate::terminal::Stdout> {
    /// Build a program over the process stdio (`stdin` + `stdout`).
    pub fn stdio() -> io::Result<Self> {
        Self::new(Terminal::stdio())
    }
}

impl Program<crate::terminal::TtyInput, crate::terminal::TtyOutput> {
    /// Build a program over the controlling terminal (`/dev/tty`, or
    /// `CONIN$`/`CONOUT$` on Windows), useful when stdio is redirected.
    pub fn open() -> io::Result<Self> {
        Self::new(Terminal::open()?)
    }
}
