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
//! - the inline origin that maps mouse coordinates into the managed area.
//!
//! Reads hand each event to you without changes. Replies to terminal
//! queries are ordinary events: your read loop matches them to its requests.
//! Capability discovery belongs to the application:
//! [`Probe::query_capabilities`] returns a [`Capabilities`] record that your read loop
//! fills, and [`Program::apply_defaults`] acts on it using [`ProgramOptions`].
//!
//! Drawing is not on `Program`. Reach the renderer with
//! [`screen_mut`](Program::screen_mut) and call
//! [`render`](Screen::render) on it — that is the only `render` in the crate,
//! and the only `flush`.
//!
//! Construction is inert: [`Program::new`] (and the [`stdio`](Program::stdio)
//! / [`open`](Program::open) shortcuts) only build the program. Begin a
//! session with [`Program::init`], which enters raw mode. Nothing is probed
//! unless you ask: call [`Probe::query_capabilities`] for that. Teardown is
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
//! let event = program.read_event()?; // handle input and replies in your loop
//! program.finish()?; // restore the terminal
//! # Ok(())
//! # }
//! ```
//!
//! [`Program::run`] wraps that lifecycle around a closure, and restores the
//! terminal when the closure fails or panics.
//!
//! # Options and defaults
//!
//! [`new`](Program::new), [`stdio`](Program::stdio), and [`open`](Program::open)
//! store [`ProgramOptions::default`]. Use [`with_options`](Program::with_options)
//! to select bracketed paste, mouse tracking, and the initial color profile.
//! [`init`](Program::init) applies those startup settings.
//!
//! A [`Probe`] selects explicit capability queries. Create it from
//! [`Program::env`], write through [`Program::screen_mut`], then flush.
//! Record replies with [`Capabilities::record`] and detect the final
//! [`Event::PrimaryDeviceAttributes`] in your input loop.
//! [`ProgramOptions`] selects which supported defaults to adopt.
//! Pass the record to [`apply_defaults`](Program::apply_defaults).
//!
//! [`Terminal`]: crate::terminal::Terminal
//! [`EventSource`]: crate::event::EventSource
//! [`Probe`]: crate::probe::Probe
//! [`Probe::query_capabilities`]: crate::probe::Probe::query_capabilities
//! [`Capabilities`]: crate::probe::Capabilities
//! [`Capabilities::record`]: crate::probe::Capabilities::record

mod modes;
mod state;
#[cfg(test)]
mod tests;

pub use crate::ansi::program_resume::ProgramResume;
pub use crate::ansi::program_status::{ProgramStatus, ProgramStatusKind, ProgramStatusState};
pub use state::State;

use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bitflags::bitflags;

use crate::ansi::{mode, progress};
use crate::color::Profile;
use crate::event::Input;
use crate::event::{DecoderFlags, Event, EventSource, KeyCode};
use crate::layout::Position;
use crate::probe::{Capabilities, Probe, Terminator};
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
    source_waker: crate::event::Waker,
    state: state::State,
    options: ProgramOptions,
    /// Physical screen coordinate (0-based, from the terminal's top-left) of
    /// the managed area's top-left cell, set by
    /// [`set_origin`](Self::set_origin). Only meaningful inline; fullscreen
    /// [`origin`](Self::origin) is always `(0, 0)`.
    origin: Position,
}

/// Options for session setup.
///
/// Constructors store these options. [`Program::init`] applies startup
/// settings, and [`Program::apply_defaults`] uses the adoption preferences.
/// [`Probe`] selects queries.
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
    /// [`apply_defaults`](Program::apply_defaults) can later upgrade it
    /// to truecolor when the terminal reports direct-color support.
    pub color_profile: Option<Profile>,
    /// How to read the ambiguous legacy keys.
    ///
    /// Defaults to [`empty`](DecoderFlags::empty). LF reads as Ctrl+J;
    /// [`DecoderFlags::LF_IS_ENTER`] selects Enter instead. See [`DecoderFlags`]
    /// for all mappings. Use [`Program::set_decoder_flags`] to change the
    /// active flags after initialization.
    pub legacy_keys: DecoderFlags,
    /// Adopt grapheme-cluster mode when the capability record confirms support.
    ///
    /// Defaults to `true`. Takes effect through [`Program::apply_defaults`],
    /// after a support reply. An explicit mode choice takes precedence.
    pub prefer_grapheme_clusters: bool,
    /// Adopt in-band resize when the capability record confirms support.
    ///
    /// Defaults to `true`. Takes effect through [`Program::apply_defaults`],
    /// after a support reply. An explicit mode choice takes precedence.
    pub prefer_in_band_resize: bool,
    /// Adopt synchronized output when the capability record confirms support.
    ///
    /// Defaults to `true`. Takes effect through [`Program::apply_defaults`].
    /// The first supporting record settles this preference, including an
    /// opt-out. Use this preference for a session-wide choice.
    pub prefer_synchronized_output: bool,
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
            prefer_grapheme_clusters: true,
            prefer_in_band_resize: true,
            prefer_synchronized_output: true,
            ..Self::new()
        }
    }
}

impl ProgramOptions {
    /// Create options with optional modes and decoder flags disabled.
    ///
    /// The color profile is detected from the environment and output.
    /// [`Program::init`] still enters raw mode and sets up the session.
    /// [`Default`] also enables bracketed paste.
    pub const fn new() -> Self {
        Self {
            bracketed_paste: false,
            mouse: None,
            color_profile: None,
            legacy_keys: DecoderFlags::empty(),
            prefer_grapheme_clusters: false,
            prefer_in_band_resize: false,
            prefer_synchronized_output: false,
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
    /// counterpart to [`Capabilities`], which holds only what the terminal
    /// answered.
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

    /// Set whether the screen wraps rendered frames in synchronized output.
    ///
    /// This changes rendering only. It does not check terminal support or
    /// send a mode request. The setting takes effect on the next render.
    /// [`Self::apply_defaults`] preserves this choice.
    ///
    /// ```no_run
    /// # use uncurses::program::Program;
    /// # fn main() -> std::io::Result<()> {
    /// # let mut program = Program::open()?;
    /// program.set_synchronized_output(false);
    /// # Ok(())
    /// # }
    /// ```
    pub fn set_synchronized_output(&mut self, enabled: bool) {
        self.screen.set_synchronized_output(enabled);
        self.state
            .chosen
            .insert(crate::ansi::mode::Mode::SYNCHRONIZED_OUTPUT);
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
        let ready = self.source.lock().unwrap().poll(timeout)?;
        Ok(ready)
    }

    /// Take the next queued event without reading more input.
    /// Returns `Ok(None)` when the queue is empty. See [`EventSource::try_read`].
    ///
    /// Events returned through [`unread_event`](Self::unread_event) come
    /// first. Reads never write to the terminal and never change program
    /// state.
    pub fn try_read_event(&mut self) -> io::Result<Option<Event>> {
        Ok(self.source.lock().unwrap().try_read())
    }

    /// Block until the next event. See [`EventSource::read`].
    pub fn read_event(&mut self) -> io::Result<Event> {
        self.source.lock().unwrap().read()
    }

    /// Wait up to `timeout` for the next event. `Ok(None)` means that none
    /// arrived. See [`EventSource::read_timeout`].
    ///
    /// ```no_run
    /// # fn main() -> std::io::Result<()> {
    /// # let mut program = uncurses::program::Program::stdio()?;
    /// use std::time::Duration;
    ///
    /// // Draw a frame about 60 times a second until a key is pressed.
    /// let frame = Duration::from_millis(16);
    /// loop {
    ///     program.screen_mut().render()?;
    ///     if let Some(event) = program.read_event_timeout(frame)?
    ///         && event.is_key_press()
    ///     {
    ///         break;
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub fn read_event_timeout(&mut self, timeout: Duration) -> io::Result<Option<Event>> {
        self.source.lock().unwrap().read_timeout(timeout)
    }

    /// Return an event to the front of the input queue, so the next
    /// [`read_event`](Self::read_event) / [`try_read_event`](Self::try_read_event)
    /// yields it before anything already queued. Restore a batch in original
    /// order by unreading in reverse.
    ///
    /// The shared [`event_source`](Self::event_source) holds these events,
    /// so synchronous readers and async streams can receive them.
    ///
    /// A synchronous reader blocked on the shared source is interrupted, so
    /// this call does not wait for input.
    pub fn unread_event(&mut self, event: Event) {
        lock_source_interrupting_readers(&self.source, &self.source_waker)
            .unwrap_or_else(|_| self.source.lock().unwrap())
            .unread(event);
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
    /// The stream yields the same events as [`read_event`](Self::read_event).
    /// Pass each event to [`Capabilities::record`] while a capability batch
    /// is pending. Read through the stream *or* through `read_event` in steady
    /// state, not both at once: a shared source hands each event to whichever
    /// consumer drains it first.
    #[cfg(feature = "async")]
    pub fn event_stream(&self) -> crate::event::EventStream<I>
    where
        I: 'static,
    {
        crate::event::EventStream::from_shared(Arc::clone(&self.source))
    }

    // --- Inline origin ----------------------------------------------------

    /// Read-only record of the modes and settings selected through this
    /// program.
    pub fn state(&self) -> &State {
        &self.state
    }

    /// The physical screen coordinate of the managed area's top-left cell.
    /// Always `(0, 0)` in fullscreen. Inline it holds the last value given to
    /// [`set_origin`](Self::set_origin), and `(0, 0)` before that.
    pub fn origin(&self) -> Position {
        if self.screen.fullscreen() {
            Position::ORIGIN
        } else {
            self.origin
        }
    }

    /// Store `position` as the origin, with its row clipped so that the
    /// managed area stays on a terminal `terminal_height` rows tall.
    fn clip_origin(&mut self, position: Position, terminal_height: Option<u16>) {
        let height = self.screen.size().height;
        let max_y = terminal_height.unwrap_or(height).saturating_sub(height);
        self.origin = Position::new(position.x, position.y.min(max_y));
    }

    /// Translate a mouse event's screen coordinates into coordinates relative
    /// to the managed area, by subtracting the [`origin`](Self::origin).
    /// In fullscreen, the coordinates do not change.
    pub fn mouse_to_origin(&self, mouse: crate::event::Mouse) -> crate::event::Mouse {
        let origin = self.origin();
        crate::event::Mouse::new(
            mouse.x.saturating_sub(origin.x),
            mouse.y.saturating_sub(origin.y),
            mouse.button,
            mouse.modifiers,
        )
    }

    // --- Capabilities -----------------------------------------------------

    /// Send the queries that `probe` selects and wait up to `timeout` for the
    /// replies.
    ///
    /// Replies go into the returned record. Other events, such as keys typed
    /// during the wait, return to the front of the input queue in order.
    /// The wait ends early at the terminal's Primary DA reply, which follows
    /// the others. After a timeout the record holds the replies so far, and
    /// [`primary_device_attributes`](Capabilities::primary_device_attributes)
    /// is `None`.
    ///
    /// This blocks, so call it during startup. To keep handling events while
    /// replies arrive, or to wait in async code, use
    /// [`Probe::query_capabilities`](crate::probe::Probe::query_capabilities)
    /// and record the replies in your own loop. Settings change only when you
    /// pass the record to [`apply_defaults`](Self::apply_defaults).
    ///
    /// # Errors
    ///
    /// Returns write errors and fatal input errors.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use std::time::Duration;
    /// use uncurses::{probe::Probe, program::Program};
    ///
    /// # fn main() -> std::io::Result<()> {
    /// Program::stdio()?.run(|program| {
    ///     let mut probe = Probe::new(program.env());
    ///     probe.background_color = true;
    ///     let caps = program.query_capabilities(&probe, Duration::from_millis(300))?;
    ///     program.apply_defaults(&caps)
    /// })
    /// # }
    /// ```
    pub fn query_capabilities(
        &mut self,
        probe: &Probe,
        timeout: Duration,
    ) -> io::Result<Capabilities> {
        let mut caps = probe.query_capabilities(&mut self.screen, Terminator::PrimaryDa)?;
        if probe.eaw_width {
            // The measurement leaves the cursor at column zero and erases
            // the cells it wrote.
            if let Some(position) = self.screen.tracked_cursor() {
                self.screen.set_tracked_cursor(Position::new(0, position.y));
            }
            self.screen.invalidate();
        }
        self.screen.flush()?;

        let mut others = Vec::new();
        let result = self.collect_replies(&mut caps, &mut others, timeout);
        for event in others.into_iter().rev() {
            self.unread_event(event);
        }
        result.map(|()| caps)
    }

    /// Record replies until Primary DA or the timeout. Append every other
    /// event to `others`.
    fn collect_replies(
        &mut self,
        caps: &mut Capabilities,
        others: &mut Vec<Event>,
        timeout: Duration,
    ) -> io::Result<()> {
        let deadline = Instant::now() + timeout;
        while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
            let Some(event) = self.read_event_timeout(remaining)? else {
                break;
            };
            if !caps.record_reply(&event) {
                others.push(event);
                continue;
            }
            match event {
                Event::PrimaryDeviceAttributes(_) => break,
                // A report on row one also decodes as F3, just before it.
                Event::CursorPosition { position, page: 0 } if position.y == 0 => {
                    others.pop_if(|event| {
                        event
                            .as_key_press()
                            .is_some_and(|key| key.code == KeyCode::F(3))
                    });
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Apply supported defaults from a record using the retained program options.
    ///
    /// Call after the application's capability batch, or when later replies
    /// update the record.
    ///
    /// - Synchronized output, grapheme clusters, and in-band resize are
    ///   adopted when the terminal reports them and the matching
    ///   `prefer_*` field in [`ProgramOptions`] is set. Grapheme clusters and
    ///   in-band resize are terminal modes, so adoption writes them.
    /// - A Backarrow mode report sets how the decoder reads Backspace, until
    ///   [`set_backspace_mode`](Self::set_backspace_mode) selects a mode.
    /// - A measured East Asian Ambiguous width updates
    ///   [`Screen::set_ambiguous_wide`]. Rewrite existing text after a change.
    /// - An `RGB` or `Tc` termcap reply upgrades the color profile to true
    ///   color.
    ///
    /// Each call sets ambiguous width and upgrades the color profile when the
    /// record reports `RGB` or `Tc`. Call [`Screen::set_ambiguous_wide`] or
    /// [`Screen::set_color_profile`] after it to choose your own values.
    ///
    /// Adoption happens only while the application has taken no position of
    /// its own. Calling a mode's `enable_*` or `disable_*` method, in either
    /// direction and at any point, settles it, and adoption settles it too. So
    /// each mode is adopted at most once, and never against an explicit
    /// choice. A synchronized-output opt-out also settles that preference.
    /// The retained options and the record stay unchanged.
    pub fn apply_defaults(&mut self, caps: &Capabilities) -> io::Result<()> {
        use crate::ansi::mode::Mode;
        for (&mode, &setting) in &caps.modes {
            if mode == Mode::BACKARROW_KEY
                && setting.is_recognized()
                && !self.state.chosen.contains(&mode)
            {
                self.source
                    .lock()
                    .unwrap()
                    .set_backspace_mode(setting.is_set());
            }
            if !setting.is_available() || self.state.chosen.contains(&mode) {
                continue;
            }
            match mode {
                // Render-affecting and free to adopt: the screen emits the
                // 2026 markers per frame, so knowing the terminal understands
                // them is all it takes. Turn it off for the session with
                // `prefer_synchronized_output`, or per frame with
                // [`Screen::set_synchronized_output`].
                Mode::SYNCHRONIZED_OUTPUT => {
                    if self.options.prefer_synchronized_output {
                        self.screen.set_synchronized_output(true);
                    }
                    self.state.chosen.insert(mode);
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
        if let Some(width) = caps.eaw_width {
            self.screen.set_ambiguous_wide(width == 2);
        }
        // The profile, not the record, answers "can I send 24-bit color":
        // the environment can establish it just as well.
        if caps.supports_termcap("RGB") || caps.supports_termcap("Tc") {
            self.screen
                .set_color_profile(crate::color::Profile::TrueColor);
        }
        Ok(())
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

    /// Apply the explicit profile or detect one from the environment.
    fn apply_color_profile(&mut self, profile: Option<Profile>, is_tty: bool) {
        let profile = profile.unwrap_or_else(|| Profile::detect_from(self.terminal.env(), is_tty));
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

impl<I, O> Program<I, O>
where
    I: Input + Copy,
    O: Write + Copy,
{
    /// Build the screen and event source over `terminal`, sizing the managed
    /// area to `size`. The color profile and renderer optimizations are
    /// detected from the terminal's environment. The terminal is
    /// left as-is.
    fn with_render(
        terminal: Terminal<I, O>,
        size: (u16, u16),
        options: ProgramOptions,
    ) -> io::Result<Self> {
        let source = Arc::new(Mutex::new(EventSource::new(terminal.input())?));
        Ok(Self::render_with_source(terminal, size, source, options))
    }

    fn render_with_source(
        terminal: Terminal<I, O>,
        size: (u16, u16),
        source: Arc<Mutex<EventSource<I>>>,
        options: ProgramOptions,
    ) -> Self {
        let env = terminal.env();
        // Provisional profile; init reapplies it with the real
        // output-is-tty signal via apply_color_profile.
        let color_profile = Profile::detect_from(env, true);
        let optimizations = Optimizations::from_env(env);
        let mut screen = Screen::new(terminal.output(), size);
        screen.set_color_profile(color_profile);
        screen.set_optimizations(optimizations);
        let source_waker = source.lock().unwrap().waker();
        Self {
            terminal,
            screen,
            source,
            source_waker,
            state: state::State::default(),
            options,
            origin: Position::ORIGIN,
        }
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
        Self::with_options(terminal, ProgramOptions::default())
    }

    /// Construct a program with explicit session options.
    ///
    /// Construction stores `options` and leaves terminal modes unchanged.
    /// Call [`Self::init`] to enter raw mode and apply startup settings.
    /// [`Self::apply_defaults`] uses the stored adoption preferences.
    pub fn with_options(terminal: Terminal<I, O>, options: ProgramOptions) -> io::Result<Self> {
        let ws = terminal.get_window_size()?;
        Self::with_render(terminal, (ws.col, ws.row), options)
    }

    /// Build a program with an existing shared input source.
    ///
    /// Use the previous program's [`event_source`](Self::event_source) to
    /// preserve queued events and incomplete input sequences across a handoff.
    /// Pause the previous program first, then resume it after this program
    /// finishes. Read from the shared source through one program at a time.
    ///
    /// Like [`Self::new`], this leaves terminal modes unchanged.
    ///
    /// # Errors
    ///
    /// Returns an error if the terminal size cannot be read.
    ///
    /// ```no_run
    /// # fn main() -> std::io::Result<()> {
    /// use uncurses::{program::{Program, ProgramOptions}, terminal::Terminal};
    ///
    /// let mut main = Program::open()?;
    /// main.init()?;
    /// main.pause()?;
    /// let mut dialog = Program::with_event_source(
    ///     Terminal::open()?,
    ///     main.event_source(),
    ///     ProgramOptions::default(),
    /// )?;
    /// dialog.init()?;
    /// dialog.finish()?;
    /// main.resume()?;
    /// main.finish()
    /// # }
    /// ```
    pub fn with_event_source(
        terminal: Terminal<I, O>,
        source: Arc<Mutex<EventSource<I>>>,
        options: ProgramOptions,
    ) -> io::Result<Self> {
        let ws = terminal.get_window_size()?;
        Ok(Self::render_with_source(
            terminal,
            (ws.col, ws.row),
            source,
            options,
        ))
    }

    /// Begin a session: enter raw mode and apply the stored startup settings.
    ///
    /// Call once after construction, before rendering.
    /// Adoption preferences take effect through [`Self::apply_defaults`].
    pub fn init(&mut self) -> io::Result<()> {
        // The decoder is the only thing that can act on this, and it is
        // behind the source, so the option is carried there as it is taken.
        #[cfg(windows)]
        lock_source_interrupting_readers(&self.source, &self.source_waker)?
            .set_decoder_flags(self.options.legacy_keys);
        #[cfg(not(windows))]
        self.set_decoder_flags(self.options.legacy_keys);
        self.enter_raw_mode()?;
        self.enable_tabs_and_bs();
        self.reset_lnm()?;
        self.autoresize()?;
        // Apply the env color profile on every path so output downsamples
        // correctly even when capability queries are skipped. Disable color
        // when the output is not a terminal unless an explicit profile is set.
        let is_tty = self.terminal.is_terminal().1;
        self.apply_color_profile(self.options.color_profile, is_tty);
        self.reset_tab_stops()?;
        if self.options.bracketed_paste {
            self.enable_bracketed_paste()?;
        }
        if let Some(tracking) = self.options.mouse {
            self.enable_mouse(tracking)?;
        }
        Ok(())
    }

    /// Run `app` inside a session: call [`init`](Self::init), run the
    /// closure, then restore the terminal as [`finish`](Self::finish) does.
    ///
    /// The terminal is restored when `app` returns an error, when setup
    /// fails partway, and when `app` panics and unwinds. A panic message
    /// prints before the unwind, so leaving the alt screen can hide it.
    ///
    /// The closure can return any error type that an [`io::Error`] converts
    /// into. Call `init` and `finish` yourself to run async code or to own
    /// the program for longer than one call.
    ///
    /// # Errors
    ///
    /// Returns the first error: from setup, then `app`, then teardown.
    ///
    /// # Examples
    ///
    /// ```no_run
    /// use uncurses::program::Program;
    /// use uncurses::style::Style;
    /// use uncurses::text::TextSurface;
    ///
    /// fn main() -> std::io::Result<()> {
    ///     Program::stdio()?.run(|program| {
    ///         program.enter_alt_screen()?;
    ///         let screen = program.screen_mut();
    ///         screen.set_str((0, 0), "hello", Style::new());
    ///         screen.render()?;
    ///         while !program.read_event()?.is_key_press() {}
    ///         Ok(())
    ///     })
    /// }
    /// ```
    pub fn run<T, E>(self, app: impl FnOnce(&mut Self) -> Result<T, E>) -> Result<T, E>
    where
        E: From<io::Error>,
    {
        /// Restores the terminal if the closure unwinds.
        struct Session<I, O>
        where
            I: Input + Copy,
            O: Write + Copy + AsTerminalHandle,
        {
            program: Program<I, O>,
            active: bool,
        }

        impl<I, O> Drop for Session<I, O>
        where
            I: Input + Copy,
            O: Write + Copy + AsTerminalHandle,
        {
            fn drop(&mut self) {
                if self.active {
                    // The panic is already on its way to the caller.
                    let _ = self.program.pause();
                }
            }
        }

        let mut session = Session {
            program: self,
            active: true,
        };
        let result = match session.program.init() {
            Ok(()) => app(&mut session.program),
            Err(error) => Err(error.into()),
        };
        session.active = false;
        let finish = session.program.pause();
        let value = result?;
        finish?;
        Ok(value)
    }

    /// Query the current terminal window size through
    /// [`Terminal::get_window_size`]. The operating system answers, so
    /// nothing is written to the terminal. Some platforms (the Windows
    /// console) report no pixel dimensions. Use
    /// [`request_window_pixel_size`](Self::request_window_pixel_size) there.
    pub fn get_window_size(&self) -> io::Result<crate::terminal::Winsize> {
        self.terminal.get_window_size()
    }

    /// Set the inline [`origin`](Self::origin).
    ///
    /// To measure the origin, call [`request_origin`](Self::request_origin).
    /// It moves the cursor to the managed area's top-left cell and requests
    /// the cursor position:
    ///
    /// ```no_run
    /// # fn main() -> std::io::Result<()> {
    /// # let mut program = uncurses::program::Program::stdio()?;
    /// program.request_origin()?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// Pass the position of the matching
    /// [`CursorPosition`](crate::event::Event::CursorPosition) reply here.
    /// Cursor reports carry no request ID and arrive in request order, so
    /// count the origin requests that wait for a reply. Measure again after a
    /// resize and after [`resume`](Self::resume), because both can move the
    /// managed area.
    ///
    /// The row is clipped so that the managed area stays on screen: its top
    /// row is at most `terminal_height - area_height`. This covers a reply to
    /// a request sent before the first render, which can report a row that
    /// the render then scrolls. The terminal height comes from
    /// [`get_window_size`](Self::get_window_size). When that query fails, the
    /// row becomes 0.
    pub fn set_origin(&mut self, position: Position) {
        let terminal_height = self.terminal.get_window_size().ok().map(|ws| ws.row);
        self.clip_origin(position, terminal_height);
    }

    /// Re-query the terminal size and resize the managed area to fit: the full
    /// terminal size when fullscreen, or the terminal width with the current
    /// managed height preserved when inline. Nothing is asked of the
    /// terminal: this reads the size the operating system already knows.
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
            let mut source = lock_source_interrupting_readers(&source, &self.source_waker);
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
        let mut source = lock_source_interrupting_readers(&source, &self.source_waker)?;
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

fn lock_source_interrupting_readers<'a, I: Input>(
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

/// A [`Program`] over process standard input and output, as built by
/// [`Program::stdio`]. Use it to name the program in function signatures.
///
/// ```no_run
/// use uncurses::program::{Program, StdProgram};
///
/// fn run(program: &mut StdProgram) -> std::io::Result<()> {
///     program.enter_alt_screen()
/// }
///
/// # fn main() -> std::io::Result<()> {
/// let mut program = Program::stdio()?;
/// program.init()?;
/// let result = run(&mut program);
/// let finish = program.finish();
/// result.and(finish)
/// # }
/// ```
pub type StdProgram = Program<crate::terminal::Stdin, crate::terminal::Stdout>;

impl StdProgram {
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
